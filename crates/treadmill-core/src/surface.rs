//! What the product says it can do, and how much of that is seen to work.
//!
//! A campaign may keep a table of capabilities next to its mission
//! ([`SURFACE_FILE`]). Each names the scenarios it has to hold up in, and
//! the experiment that tries them:
//!
//! ```toml
//! [[capability]]
//! id = "combat.melee"
//! experiment = "play"
//! scenarios = ["1v1", "group", "zero-hp"]
//! ```
//!
//! The experiment reports a scenario like any other number, under the key
//! `<capability>.<scenario>`: 1 when it holds up, 0 when it does not. What
//! it does not report was not tried. So the table has three kinds of cell,
//! and the ones that do not pass are the gaps a planner looks at when it
//! has to think of something to do.
//!
//! How many scenarios pass is a number the campaign can hold on to like any
//! other: the metric [`SURFACE_PASSING`]. It is a count and not a share,
//! so that a table that grows makes nothing look worse.
//!
//! The file is one of the protected paths. An agent may propose to change
//! it, and a person decides.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::metrics::{ExperimentConfig, MAX_METRIC_KEY_LEN, Trials, is_valid_metric_key};

/// Where the table is, from the root of the repository.
pub const SURFACE_FILE: &str = ".treadmill/surface.toml";

/// What a metric over the table begins with, in place of an experiment.
pub const SURFACE: &str = "surface";

/// The metric that counts the scenarios that pass.
pub const SURFACE_PASSING: &str = "surface.passing";

/// Most scenarios a table may have in all.
pub const MAX_SCENARIOS: usize = 1000;

/// How many capabilities with gaps a planner is told about.
const LISTED_CAPABILITIES: usize = 10;

/// How many scenarios of each kind are named for one capability.
const LISTED_SCENARIOS: usize = 8;

/// Something the product says it can do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Capability {
    /// Its name, unique in the table. Dots may divide it into areas.
    pub id: String,
    /// The experiment that tries its scenarios.
    pub experiment: String,
    /// The situations it has to hold up in.
    pub scenarios: Vec<String>,
}

/// The table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Surface {
    /// The capabilities, in the order of the file.
    pub capabilities: Vec<Capability>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSurface {
    #[serde(default, rename = "capability")]
    capabilities: Vec<RawCapability>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCapability {
    id: String,
    experiment: Option<String>,
    scenarios: Vec<String>,
}

/// What is known about one scenario on one commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cell {
    /// Every trial reported that it holds up.
    Passing,
    /// A trial reported that it does not.
    Failing,
    /// Not every trial reported anything about it.
    Untried,
}

/// The table filled in for one commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// The cells, by `<capability>.<scenario>`.
    pub cells: BTreeMap<String, Cell>,
}

impl Surface {
    /// Reads the table. `experiments` are the ones the campaign defines.
    ///
    /// A capability may leave out its experiment when there is only one.
    ///
    /// # Errors
    ///
    /// Returns everything that is wrong, as pairs of a key and a sentence.
    pub fn from_toml_str(
        text: &str,
        experiments: &[ExperimentConfig],
    ) -> Result<Self, Vec<(String, String)>> {
        let raw: RawSurface =
            toml::from_str(text).map_err(|error| vec![(String::new(), error.to_string())])?;
        let mut problems = Vec::new();
        let mut problem = |key: String, message: String| problems.push((key, message));
        if raw.capabilities.is_empty() {
            problem(
                "capability".to_owned(),
                "there is none; add a [[capability]] table or remove the file".to_owned(),
            );
        }
        let scenarios: usize = raw.capabilities.iter().map(|one| one.scenarios.len()).sum();
        if scenarios > MAX_SCENARIOS {
            problem(
                "capability".to_owned(),
                format!("there are {scenarios} scenarios in all; the limit is {MAX_SCENARIOS}"),
            );
        }
        let mut seen = BTreeSet::new();
        let mut capabilities = Vec::new();
        for (index, one) in raw.capabilities.into_iter().enumerate() {
            let key = |field: &str| format!("capability[{index}].{field}");
            if !is_valid_metric_key(&one.id) {
                problem(
                    key("id"),
                    format!(
                        "{:?} is not a name a capability can have; use letters, digits, dots, \
                         hyphens and underscores, starting with a letter or a digit",
                        one.id
                    ),
                );
            } else if !seen.insert(one.id.clone()) {
                problem(key("id"), format!("{:?} is there twice", one.id));
            }
            let experiment = match (&one.experiment, experiments) {
                (Some(named), _) => {
                    if !experiments.iter().any(|known| known.name == *named) {
                        problem(
                            key("experiment"),
                            format!("there is no experiment named {named:?} in treadmill.toml"),
                        );
                    }
                    named.clone()
                }
                (None, [only]) => only.name.clone(),
                (None, _) => {
                    problem(
                        key("experiment"),
                        format!(
                            "is required: treadmill.toml defines {} experiments, and one of them \
                             has to try the scenarios",
                            experiments.len()
                        ),
                    );
                    String::new()
                }
            };
            if one.scenarios.is_empty() {
                problem(
                    key("scenarios"),
                    "must name at least one scenario".to_owned(),
                );
            }
            let mut names = BTreeSet::new();
            for (place, scenario) in one.scenarios.iter().enumerate() {
                let key = format!("capability[{index}].scenarios[{place}]");
                if !is_valid_metric_key(scenario) || scenario.contains('.') {
                    problem(
                        key,
                        format!(
                            "{scenario:?} is not a name a scenario can have; use letters, \
                             digits, hyphens and underscores, starting with a letter or a digit"
                        ),
                    );
                } else if !names.insert(scenario) {
                    problem(key, format!("{scenario:?} is there twice"));
                } else if one.id.len() + 1 + scenario.len() > MAX_METRIC_KEY_LEN {
                    problem(
                        key,
                        format!(
                            "\"{}.{scenario}\" is longer than the {MAX_METRIC_KEY_LEN} bytes a \
                             key in a metrics file may have",
                            one.id
                        ),
                    );
                }
            }
            capabilities.push(Capability {
                id: one.id,
                experiment,
                scenarios: one.scenarios,
            });
        }
        if problems.is_empty() {
            Ok(Self { capabilities })
        } else {
            Err(problems)
        }
    }

    /// How many scenarios there are in all.
    #[must_use]
    pub fn scenarios(&self) -> usize {
        self.capabilities
            .iter()
            .map(|one| one.scenarios.len())
            .sum()
    }

    /// Fills the table in from what the trials reported.
    ///
    /// # Errors
    ///
    /// Says which experiment gave nothing, when one did: what a failed run
    /// says about the scenarios is nothing, and not that they fail.
    pub fn fill_in(&self, trials: &[Trials<'_>]) -> Result<Coverage, String> {
        let mut cells = BTreeMap::new();
        for capability in &self.capabilities {
            let Some(run) = trials
                .iter()
                .find(|run| run.experiment == capability.experiment)
            else {
                return Err(format!(
                    "the experiment {} was not run",
                    capability.experiment
                ));
            };
            if let Some((trial, why)) = run.gave_nothing {
                return Err(format!(
                    "trial {trial} of the experiment {} gave nothing: {why}",
                    capability.experiment
                ));
            }
            for scenario in &capability.scenarios {
                let key = format!("{}.{scenario}", capability.id);
                let reported: Vec<Option<f64>> = run
                    .values
                    .iter()
                    .map(|trial| trial.and_then(|values| values.get(&key).copied()))
                    .collect();
                let cell = if reported.iter().flatten().any(|value| *value <= 0.0) {
                    Cell::Failing
                } else if reported.is_empty() || reported.iter().any(Option::is_none) {
                    Cell::Untried
                } else {
                    Cell::Passing
                };
                cells.insert(key, cell);
            }
        }
        Ok(Coverage { cells })
    }

    /// The table in words: how far it is filled, and
    /// the capabilities with the most gaps first.
    #[must_use]
    pub fn describe(&self, coverage: &Coverage) -> String {
        let mut text = format!(
            "`{SURFACE_FILE}` lists what the product says it can do. Of its {} scenarios, {} \
             pass.\n",
            self.scenarios(),
            coverage.passing()
        );
        let mut gaps: Vec<(&Capability, Vec<&str>, Vec<&str>)> = self
            .capabilities
            .iter()
            .map(|capability| {
                let of = |wanted: Cell| {
                    capability
                        .scenarios
                        .iter()
                        .map(String::as_str)
                        .filter(|scenario| coverage.of(&capability.id, scenario) == wanted)
                        .collect::<Vec<_>>()
                };
                (capability, of(Cell::Failing), of(Cell::Untried))
            })
            .filter(|(_, failing, untried)| !failing.is_empty() || !untried.is_empty())
            .collect();
        if gaps.is_empty() {
            return text;
        }
        // The sort is stable: capabilities with as many gaps stay in the
        // order the person wrote them in.
        gaps.sort_by_key(|(_, failing, untried)| std::cmp::Reverse(failing.len() + untried.len()));
        text.push_str("\nThe gaps, the largest first:\n\n");
        for (capability, failing, untried) in gaps.iter().take(LISTED_CAPABILITIES) {
            let _ = write!(text, "- `{}`", capability.id);
            for (word, scenarios) in [("failing", failing), ("not tried", untried)] {
                if scenarios.is_empty() {
                    continue;
                }
                let _ = write!(
                    text,
                    "; {word}: {}",
                    scenarios
                        .iter()
                        .take(LISTED_SCENARIOS)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if scenarios.len() > LISTED_SCENARIOS {
                    let _ = write!(text, " and {} more", scenarios.len() - LISTED_SCENARIOS);
                }
            }
            text.push('\n');
        }
        if gaps.len() > LISTED_CAPABILITIES {
            let _ = writeln!(
                text,
                "- And {} more capabilities with gaps.",
                gaps.len() - LISTED_CAPABILITIES
            );
        }
        text
    }
}

impl Coverage {
    /// How many scenarios pass.
    #[must_use]
    pub fn passing(&self) -> usize {
        self.cells
            .values()
            .filter(|cell| **cell == Cell::Passing)
            .count()
    }

    /// What is known about a scenario.
    #[must_use]
    pub fn of(&self, capability: &str, scenario: &str) -> Cell {
        self.cells
            .get(&format!("{capability}.{scenario}"))
            .copied()
            .unwrap_or(Cell::Untried)
    }

    /// The scenarios that pass in `before` and do not here.
    #[must_use]
    pub fn lost_since<'a>(&self, before: &'a Self) -> Vec<&'a str> {
        before
            .cells
            .iter()
            .filter(|(key, cell)| {
                **cell == Cell::Passing && self.cells.get(*key) != Some(&Cell::Passing)
            })
            .map(|(key, _)| key.as_str())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn experiments(names: &[&str]) -> Vec<ExperimentConfig> {
        names
            .iter()
            .map(|name| ExperimentConfig {
                name: (*name).to_owned(),
                run: "true".to_owned(),
                timeout: Duration::from_secs(1),
                trials: 1,
                metrics_file: "metrics.json".to_owned(),
                max_output: 1024,
            })
            .collect()
    }

    const TABLE: &str = r#"
[[capability]]
id = "dice"
scenarios = ["plain", "advantage"]

[[capability]]
id = "combat.melee"
scenarios = ["1v1", "group", "zero-hp"]
"#;

    fn table() -> Surface {
        Surface::from_toml_str(TABLE, &experiments(&["play"])).unwrap()
    }

    fn reported(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), *value))
            .collect()
    }

    fn run<'a>(values: &[&'a BTreeMap<String, f64>]) -> [Trials<'a>; 1] {
        [Trials {
            experiment: "play",
            values: values.iter().map(|one| Some(*one)).collect(),
            gave_nothing: None,
        }]
    }

    #[test]
    fn a_table_is_read_and_a_single_experiment_need_not_be_named() {
        let table = table();
        assert_eq!(table.scenarios(), 5);
        assert!(
            table
                .capabilities
                .iter()
                .all(|one| one.experiment == "play")
        );
    }

    #[test]
    fn everything_that_is_wrong_with_a_table_is_said() {
        let wrong = |text: &str, names: &[&str]| {
            Surface::from_toml_str(text, &experiments(names))
                .unwrap_err()
                .into_iter()
                .map(|(key, message)| format!("{key}: {message}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(wrong("", &["play"]).contains("there is none"));
        assert!(wrong("[[capability]]\nid = 3\n", &["play"]).contains("id = 3"));
        let one = |id: &str, scenarios: &str, more: &str| {
            format!("[[capability]]\nid = \"{id}\"\nscenarios = {scenarios}\n{more}")
        };
        for (text, names, expected) in [
            (one("a b", "[\"x\"]", ""), &["play"][..], "capability[0].id"),
            (one("a", "[]", ""), &["play"], "capability[0].scenarios"),
            (one("a", "[\"x\", \"x\"]", ""), &["play"], "scenarios[1]"),
            // With a dot in it two cells could have one key.
            (one("a", "[\"x.y\"]", ""), &["play"], "scenarios[0]"),
            (one("a", "[\"x\"]", ""), &["play", "bench"], "is required"),
            (one("a", "[\"x\"]", ""), &[], "defines 0 experiments"),
            (
                one("a", "[\"x\"]", "experiment = \"other\"\n"),
                &["play"],
                "no experiment named \"other\"",
            ),
            (
                format!("{0}{0}", one("a", "[\"x\"]", "")),
                &["play"],
                "capability[1].id",
            ),
            (
                one("a", &format!("[\"{}\"]", "x".repeat(99)), ""),
                &["play"],
                "longer than",
            ),
        ] {
            let said = wrong(&text, names);
            assert!(said.contains(expected), "{expected:?} is not in:\n{said}");
        }
    }

    #[test]
    fn a_scenario_passes_when_every_trial_says_so() {
        let first = reported(&[
            ("dice.plain", 1.0),
            ("dice.advantage", 1.0),
            ("combat.melee.1v1", 1.0),
            ("combat.melee.group", 0.0),
        ]);
        let second = reported(&[
            ("dice.plain", 1.0),
            ("dice.advantage", 0.0),
            ("combat.melee.group", 1.0),
        ]);
        let coverage = table().fill_in(&run(&[&first, &second])).unwrap();
        assert_eq!(coverage.of("dice", "plain"), Cell::Passing);
        assert_eq!(coverage.of("dice", "advantage"), Cell::Failing);
        assert_eq!(coverage.of("combat.melee", "1v1"), Cell::Untried);
        assert_eq!(coverage.of("combat.melee", "group"), Cell::Failing);
        assert_eq!(coverage.of("combat.melee", "zero-hp"), Cell::Untried);
        assert_eq!(coverage.passing(), 1);
    }

    #[test]
    fn a_run_that_failed_says_nothing_about_the_scenarios() {
        let mut failed = run(&[]);
        failed[0].gave_nothing = Some((1, "the command exited with code 1"));
        let said = table().fill_in(&failed).unwrap_err();
        assert!(said.contains("trial 1 of the experiment play gave nothing"));
        assert!(table().fill_in(&[]).unwrap_err().contains("was not run"));
    }

    #[test]
    fn a_planner_is_told_of_the_largest_gap_first() {
        let some = reported(&[("dice.plain", 1.0), ("combat.melee.1v1", 0.0)]);
        let coverage = table().fill_in(&run(&[&some])).unwrap();
        let text = table().describe(&coverage);
        assert!(text.contains("Of its 5 scenarios, 1 pass"), "{text}");
        let melee = text
            .find("- `combat.melee`; failing: 1v1; not tried: group, zero-hp\n")
            .unwrap();
        let dice = text.find("- `dice`; not tried: advantage\n").unwrap();
        assert!(melee < dice, "{text}");

        let all = reported(&[
            ("dice.plain", 1.0),
            ("dice.advantage", 1.0),
            ("combat.melee.1v1", 1.0),
            ("combat.melee.group", 1.0),
            ("combat.melee.zero-hp", 1.0),
        ]);
        let full = table().fill_in(&run(&[&all])).unwrap();
        assert!(!table().describe(&full).contains("gaps"));
        assert_eq!(coverage.lost_since(&full).len(), 4);
        assert!(full.lost_since(&coverage).is_empty());
    }

    #[test]
    fn a_person_decides_about_the_table() {
        // Else an agent could make its work look complete by listing less.
        assert!(crate::DEFAULT_PROTECTED_PATHS.contains(&SURFACE_FILE));
    }
}
