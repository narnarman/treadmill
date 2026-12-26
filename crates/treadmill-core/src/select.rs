//! Which backlog item an iteration may take up.
//!
//! The planner chooses, and the engine holds it to an order. What the
//! order is computed from is the backlog as it stands on the base branch
//! and the ledger. Nothing the planner writes in its working tree moves an
//! item up or down, takes one out of the way, or brings one back.
//!
//! 1. Items that are set aside cannot be chosen: an item whose iterations
//!    failed [`SelectionPolicy::item_max_attempts`] times since it was last
//!    merged or released. A person releases it.
//! 2. After [`SelectionPolicy::kind_max_streak`] merged iterations in a row
//!    of one of the kinds in [`SelectionPolicy::streak_kinds`], items of
//!    that kind stand back while there is anything else to do.
//! 3. Of what is left, defects come first (items an experiment or a
//!    regression put there), then what a person asked for, then the rest.
//!    Within one of these, the lower `priority` number goes first. Items
//!    that are equal in both are all allowed.
//! 4. An item that is not on the base branch, which the planner has just
//!    written, can be chosen only when the rules above leave nothing.

use crate::backlog::{BacklogItem, ItemSource};
use crate::headway::DEFAULT_STALL_AFTER;
use crate::plan::WorkKind;
use crate::state::WorkHistory;
use crate::substance::same_title;

/// How many failed iterations set an item aside unless the file says
/// otherwise.
pub const DEFAULT_ITEM_MAX_ATTEMPTS: u32 = 2;

/// How many merged iterations in a row may be of one of the kinds that are
/// held to a limit, unless the file says otherwise.
pub const DEFAULT_KIND_MAX_STREAK: u32 = 3;

/// The kinds of work that are held to a limit unless the file says
/// otherwise: the ones a loop can go on doing forever without moving
/// anything.
pub const DEFAULT_STREAK_KINDS: [WorkKind; 3] =
    [WorkKind::Docs, WorkKind::Refactor, WorkKind::Chore];

/// The part of the configuration that rules the choice of work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionPolicy {
    /// An item whose iterations failed this often is set aside. 0 sets
    /// nothing aside.
    pub item_max_attempts: u32,
    /// After this many merged iterations in a row of one kind, the kind
    /// stands back. 0 holds no kind back.
    pub kind_max_streak: u32,
    /// The kinds the limit applies to.
    pub streak_kinds: Vec<WorkKind>,
    /// After this many merged iterations in a row that moved no metric the
    /// campaign ratchets, a person is told and every planner is, until one
    /// does. 0 never tells.
    pub stall_after: u32,
}

impl Default for SelectionPolicy {
    fn default() -> Self {
        Self {
            item_max_attempts: DEFAULT_ITEM_MAX_ATTEMPTS,
            kind_max_streak: DEFAULT_KIND_MAX_STREAK,
            streak_kinds: DEFAULT_STREAK_KINDS.to_vec(),
            stall_after: DEFAULT_STALL_AFTER,
        }
    }
}

impl SelectionPolicy {
    /// Whether an item that failed `failures` times is set aside.
    #[must_use]
    pub const fn sets_aside(&self, failures: u32) -> bool {
        self.item_max_attempts > 0 && failures >= self.item_max_attempts
    }

    /// The kind that has to stand back after what was merged lately, if
    /// one has.
    #[must_use]
    pub fn held_back(&self, history: &WorkHistory) -> Option<WorkKind> {
        let streak = history.kind_streak?;
        (self.kind_max_streak > 0
            && streak.merged >= self.kind_max_streak
            && self.streak_kinds.contains(&streak.kind))
        .then_some(streak.kind)
    }

    /// How many merged iterations in a row moved no metric the campaign
    /// ratchets, when that is long enough to speak of.
    #[must_use]
    pub fn stalled(&self, history: &WorkHistory) -> Option<u32> {
        let headway = history.headway.as_ref()?;
        headway
            .is_stalled(self.stall_after)
            .then_some(headway.still)
    }
}

/// Where an item stands in the order: lower goes first.
const fn rank(source: ItemSource) -> u8 {
    match source {
        ItemSource::Regression | ItemSource::Experiment => 0,
        ItemSource::Human => 1,
        ItemSource::Ideation => 2,
    }
}

/// An item that is set aside.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetAside {
    /// The item.
    pub id: String,
    /// How often its iterations failed.
    pub failures: u32,
}

/// An item that belongs to another iteration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Taken {
    /// The item.
    pub id: String,
    /// The iteration that has it.
    pub iter: u64,
    /// What that iteration is doing about it, in the words of its plan,
    /// while it is open.
    pub title: Option<String>,
}

/// What an iteration may take up, worked out from the backlog on the base
/// branch and the ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidates {
    /// The items that may be chosen, in the order of their identifiers.
    /// Empty when nothing on the base branch can be chosen: then, and only
    /// then, a new item may be.
    pub allowed: Vec<BacklogItem>,
    /// Open items that have to wait for the allowed ones, as a count.
    pub waiting: usize,
    /// Open items that are set aside.
    pub set_aside: Vec<SetAside>,
    /// Items that other open iterations work on. They are passed over as
    /// if they were not open: what comes after them may be chosen.
    pub taken: Vec<Taken>,
    /// The kind that stands back, when one does. Items of that kind are
    /// allowed all the same when nothing else is open; a new item of that
    /// kind never is.
    pub held_back: Option<WorkKind>,
    /// How many merged iterations in a row moved no ratcheted metric, when
    /// that is long enough for the planner to hear of it.
    pub stalled: Option<u32>,
    item_max_attempts: u32,
}

impl Candidates {
    /// Works out what may be chosen. `items` is the backlog on the base
    /// branch; items that are not open are passed over.
    #[must_use]
    pub fn of(items: &[BacklogItem], history: &WorkHistory, policy: &SelectionPolicy) -> Self {
        Self::beside(items, history, policy, Vec::new())
    }

    /// Works out what may be chosen beside other open iterations. `taken`
    /// names the items those have accepted plans for
    /// ([`crate::CampaignState::taken_items`], without the iteration that
    /// asks): no two iterations work on one item.
    #[must_use]
    pub fn beside(
        items: &[BacklogItem],
        history: &WorkHistory,
        policy: &SelectionPolicy,
        mut taken: Vec<Taken>,
    ) -> Self {
        taken.sort_by(|a, b| a.id.cmp(&b.id));
        let is_taken = |id: &str| taken.iter().any(|taken| taken.id == id);
        // Everything the ledger holds enough against, whether or not the
        // base branch has the item: a planner that writes the same new
        // item again and again is held to the count as well.
        let set_aside: Vec<SetAside> = history
            .item_failures
            .iter()
            .filter(|(_, failures)| policy.sets_aside(**failures))
            .map(|(id, failures)| SetAside {
                id: id.clone(),
                failures: *failures,
            })
            .collect();
        let open: Vec<&BacklogItem> = items
            .iter()
            .filter(|item| item.status.is_selectable())
            .filter(|item| !policy.sets_aside(history.failures_of(&item.id)))
            .filter(|item| !is_taken(&item.id))
            .collect();

        let held_back = policy.held_back(history);
        let others: Vec<&BacklogItem> = open
            .iter()
            .copied()
            .filter(|item| Some(item.kind) != held_back)
            .collect();
        // A kind stands back for other work. With no other work there is
        // nothing to stand back for.
        let pool = if others.is_empty() { &open } else { &others };

        let place = |item: &BacklogItem| (rank(item.source), item.priority);
        let best = pool.iter().map(|item| place(item)).min();
        let mut allowed: Vec<BacklogItem> = pool
            .iter()
            .filter(|item| Some(place(item)) == best)
            .map(|item| (*item).clone())
            .collect();
        allowed.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            waiting: open.len() - allowed.len(),
            allowed,
            set_aside,
            taken,
            held_back,
            stalled: policy.stalled(history),
            item_max_attempts: policy.item_max_attempts,
        }
    }

    /// What is wrong with choosing the item `id`, if anything. `on_base`
    /// says whether the item is on the base branch, and `kind` is the kind
    /// of the item as the planner's tree has it.
    #[must_use]
    pub fn refuse(&self, id: &str, on_base: bool, kind: WorkKind) -> Option<String> {
        if let Some(item) = self.allowed.iter().find(|item| item.id == id) {
            // The order was worked out from the item as the base branch
            // has it. A planner that rewrites its kind would get past the
            // limit on kinds.
            return (item.kind != kind).then(|| {
                format!(
                    "the item {id:?} is of the kind {:?} on the base branch, and the plan's                      tree says {:?}. A plan does not change the kind of an item that is                      already there",
                    item.kind.as_str(),
                    kind.as_str()
                )
            });
        }
        // Before everything else: a taken item may well be set aside or
        // closed on the base branch by now, and what the planner has to
        // know is that it is not theirs to take.
        if let Some(taken) = self.taken.iter().find(|taken| taken.id == id) {
            return Some(format!(
                "the item {id:?} is with iteration {}, which works on it or has just finished \
                 with it, and one item is worked on by one iteration at a time. {}",
                taken.iter,
                self.instead()
            ));
        }
        if let Some(aside) = self.set_aside.iter().find(|aside| aside.id == id) {
            return Some(format!(
                "the item {id:?} is set aside: {} that worked on it failed, and \
                 loop.item_max_attempts is {}. It cannot be planned until a person releases it \
                 (`treadmill backlog release {id}`). {}",
                iterations(aside.failures),
                self.item_max_attempts,
                self.instead()
            ));
        }
        if !self.allowed.is_empty() {
            return Some(if on_base {
                format!(
                    "the item {id:?} has to wait: other items come before it. {}",
                    self.instead()
                )
            } else {
                format!(
                    "the item {id:?} is new, and a new item can be planned only when nothing \
                     on the base branch can be. Leave its file where it is, for a later \
                     iteration. {}",
                    self.instead()
                )
            });
        }
        // Nothing on the base branch can be chosen.
        if on_base {
            // It is neither allowed nor set aside, so on the base branch
            // it is not open: somebody closed it, blocked it or dropped
            // it. The planner's tree says it is open, or the caller would
            // not ask.
            return Some(format!(
                "the item {id:?} is not open on the base branch, and a plan does not open it                  again. {}",
                self.instead()
            ));
        }
        match self.held_back {
            Some(held) if held == kind => Some(format!(
                "the item {id:?} is of the kind {:?}, and the last merged iterations were all \
                 of that kind (loop.kind_max_streak). Plan work of another kind",
                held.as_str()
            )),
            _ => None,
        }
    }

    /// What is wrong with a new item of this title, when another open
    /// iteration works on a plan of the same title.
    #[must_use]
    pub fn refuse_title(&self, title: &str) -> Option<String> {
        let taken = self.taken.iter().find(|taken| {
            taken
                .title
                .as_deref()
                .is_some_and(|theirs| same_title(theirs, title))
        })?;
        Some(format!(
            "iteration {} works on {title:?} already, as the item {:?}. {}",
            taken.iter,
            taken.id,
            self.instead()
        ))
    }

    fn instead(&self) -> String {
        if self.allowed.is_empty() {
            "Nothing on the base branch can be planned: write a new item and plan that".to_owned()
        } else {
            format!(
                "Plan one of: {}",
                self.allowed
                    .iter()
                    .map(|item| item.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }

    /// The candidates as a planner is told about them.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut text = String::new();
        if self.allowed.is_empty() {
            text.push_str(
                "No item on the base branch can be planned. Write a new item file and plan \
                 that one. Take what the mission still lacks. When it lacks nothing, take the \
                 smallest thing that makes what is there more reliable: a defect you have \
                 seen, a case without a test, a wrong sentence in the documents. Do not \
                 invent features that the mission does not ask for.\n",
            );
        } else {
            text.push_str("You may plan one of these items, and no other:\n\n");
            for item in &self.allowed {
                text.push_str(&format!(
                    "- `{}`: {} ({}, priority {}, from {})\n",
                    item.id,
                    item.title,
                    item.kind.as_str(),
                    item.priority,
                    item.source.as_str()
                ));
            }
            if self.waiting > 0 {
                text.push_str(&format!(
                    "\n{} wait behind these. Defects come first, then what a person asked \
                     for, then the rest, each by priority.\n",
                    if self.waiting == 1 {
                        "1 more open item has to".to_owned()
                    } else {
                        format!("{} more open items have to", self.waiting)
                    }
                ));
            }
            text.push_str(
                "\nYou may add new items to the backlog for later iterations. A new item \
                 cannot be planned now.\n",
            );
        }
        if let Some(kind) = self.held_back {
            text.push_str(&format!(
                "\nThe last merged iterations were all of the kind `{}`. Work of that kind \
                 stands back while there is anything else to do, and a new item of that kind \
                 cannot be planned now.\n",
                kind.as_str()
            ));
        }
        if let Some(merged) = self.stalled {
            text.push_str(&format!(
                "\nThe campaign has stopped getting anywhere: the last {merged} merged iterations \
                 made none of its ratcheted metrics better. More work like theirs will not \
                 either. Look at what they did and do something else: of the items you may plan, \
                 take the one most likely to move a metric, and say in the plan which one and \
                 why. A new item has to be about something that holds a metric back.\n"
            ));
        }
        if !self.taken.is_empty() {
            text.push_str("\nWith other iterations, and not to be planned:\n\n");
            for taken in &self.taken {
                text.push_str(&format!("- `{}`: iteration {}", taken.id, taken.iter));
                if let Some(title) = &taken.title {
                    text.push_str(&format!(", \"{title}\""));
                }
                text.push('\n');
            }
            text.push_str(
                "\nThe same work under another name is still the same work, and only one of the \
                 two would be merged. Where there is a choice, plan work in other files.\n",
            );
        }
        if !self.set_aside.is_empty() {
            text.push_str("\nSet aside, and not to be planned until a person releases them:\n\n");
            for aside in &self.set_aside {
                text.push_str(&format!(
                    "- `{}`: {} failed\n",
                    aside.id,
                    iterations(aside.failures)
                ));
            }
        }
        text.truncate(text.trim_end().len());
        text
    }
}

fn iterations(count: u32) -> String {
    if count == 1 {
        "1 iteration".to_owned()
    } else {
        format!("{count} iterations")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backlog::ItemStatus;
    use crate::headway::Headway;
    use crate::state::KindStreak;

    fn item(id: &str, kind: WorkKind, source: ItemSource, priority: u32) -> BacklogItem {
        BacklogItem {
            id: id.to_owned(),
            title: format!("The work of {id}"),
            kind,
            status: ItemStatus::Open,
            priority,
            source,
            attempts: 0,
            created_iter: 0,
        }
    }

    #[test]
    fn a_new_item_does_not_say_what_another_iteration_is_doing() {
        let taken = |title: Option<&str>| {
            Candidates::beside(
                &[],
                &WorkHistory::default(),
                &SelectionPolicy::default(),
                vec![Taken {
                    id: "menu".to_owned(),
                    iter: 7,
                    title: title.map(str::to_owned),
                }],
            )
        };
        let beside = taken(Some("Add a pause menu"));
        let refused = beside.refuse_title("add a PAUSE menu.").unwrap();
        assert!(refused.contains("iteration 7"), "{refused}");
        assert_eq!(beside.refuse_title("Add a start menu"), None);
        // One that has ended and lies with a person has no title on record.
        assert_eq!(taken(None).refuse_title("Add a pause menu"), None);
    }

    #[test]
    fn a_planner_hears_of_it_when_nothing_moves_any_more() {
        let still = |still| WorkHistory {
            headway: Some(Headway {
                still,
                ..Headway::default()
            }),
            ..WorkHistory::default()
        };
        let policy = SelectionPolicy {
            stall_after: 4,
            ..SelectionPolicy::default()
        };
        let quiet = Candidates::of(&[], &still(3), &policy);
        assert_eq!(quiet.stalled, None);
        assert!(!quiet.describe().contains("ratcheted"));
        let told = Candidates::of(&[], &still(4), &policy);
        assert_eq!(told.stalled, Some(4));
        assert!(told.describe().contains("the last 4 merged iterations"));
        // It is advice. What may be chosen stays what it was.
        assert_eq!(told.allowed, quiet.allowed);
        assert_eq!(told.refuse("new", false, WorkKind::Test), None);
        let off = SelectionPolicy {
            stall_after: 0,
            ..policy
        };
        assert_eq!(off.stalled(&still(400)), None);
        // A campaign that ratchets nothing has nothing to stand still.
        let none = WorkHistory::default();
        assert_eq!(SelectionPolicy::default().stalled(&none), None);
    }

    fn ids(candidates: &Candidates) -> Vec<&str> {
        candidates
            .allowed
            .iter()
            .map(|item| item.id.as_str())
            .collect()
    }

    fn history(failures: &[(&str, u32)], streak: Option<(WorkKind, u32)>) -> WorkHistory {
        WorkHistory {
            item_failures: failures
                .iter()
                .map(|(id, count)| ((*id).to_owned(), *count))
                .collect(),
            kind_streak: streak.map(|(kind, merged)| KindStreak { kind, merged }),
            headway: None,
        }
    }

    #[test]
    fn defects_come_before_what_people_ask_for_and_that_before_the_rest() {
        let policy = SelectionPolicy::default();
        let mut items = vec![
            item("idea", WorkKind::Feature, ItemSource::Ideation, 1),
            item("asked", WorkKind::Feature, ItemSource::Human, 5),
            item("found", WorkKind::Bug, ItemSource::Experiment, 9),
            item("broke", WorkKind::Bug, ItemSource::Regression, 9),
        ];
        let all = Candidates::of(&items, &WorkHistory::default(), &policy);
        assert_eq!(ids(&all), ["broke", "found"]);
        assert_eq!(all.waiting, 2);
        items.truncate(2);
        assert_eq!(
            ids(&Candidates::of(&items, &WorkHistory::default(), &policy)),
            ["asked"]
        );
        items.truncate(1);
        assert_eq!(
            ids(&Candidates::of(&items, &WorkHistory::default(), &policy)),
            ["idea"]
        );
    }

    #[test]
    fn within_one_rank_the_lower_priority_number_goes_first_and_equals_are_all_allowed() {
        let items = [
            item("c", WorkKind::Feature, ItemSource::Human, 2),
            item("a", WorkKind::Feature, ItemSource::Human, 2),
            item("b", WorkKind::Feature, ItemSource::Human, 3),
        ];
        let candidates =
            Candidates::of(&items, &WorkHistory::default(), &SelectionPolicy::default());
        assert_eq!(ids(&candidates), ["a", "c"]);
        assert_eq!(candidates.waiting, 1);
        assert_eq!(candidates.refuse("a", true, WorkKind::Feature), None);
        let refused = candidates.refuse("b", true, WorkKind::Feature).unwrap();
        assert!(
            refused.contains("has to wait") && refused.contains("Plan one of: a, c"),
            "{refused}"
        );
    }

    #[test]
    fn what_another_iteration_works_on_is_passed_over_and_the_next_comes_up() {
        let items = [
            item("first", WorkKind::Bug, ItemSource::Regression, 1),
            item("second", WorkKind::Feature, ItemSource::Human, 1),
            item("third", WorkKind::Feature, ItemSource::Ideation, 1),
        ];
        let policy = SelectionPolicy::default();
        let taken = |ids: &[(&str, u64)]| -> Vec<Taken> {
            ids.iter()
                .map(|(id, iter)| Taken {
                    id: (*id).to_owned(),
                    iter: *iter,
                    title: (*iter == 4).then(|| "Mend the first".to_owned()),
                })
                .collect()
        };
        let alone = Candidates::of(&items, &WorkHistory::default(), &policy);
        assert_eq!(ids(&alone), ["first"]);
        assert_eq!(
            alone,
            Candidates::beside(&items, &WorkHistory::default(), &policy, vec![])
        );

        let beside = Candidates::beside(
            &items,
            &WorkHistory::default(),
            &policy,
            taken(&[("first", 4)]),
        );
        // The defect is in hand, so the lane takes what comes after it.
        assert_eq!(ids(&beside), ["second"]);
        assert_eq!(beside.waiting, 1);
        assert_eq!(beside.refuse("second", true, WorkKind::Feature), None);
        let refusal = beside.refuse("first", true, WorkKind::Bug).unwrap();
        assert!(
            refusal.starts_with("the item \"first\" is with iteration 4"),
            "{refusal}"
        );
        assert!(refusal.ends_with("Plan one of: second"), "{refusal}");
        let told = beside.describe();
        assert!(
            told.contains(
                "With other iterations, and not to be planned:\n\n- `first`: iteration 4, \
                 \"Mend the first\"\n"
            ),
            "{told}"
        );
        assert!(!alone.describe().contains("With other"));

        // With everything on the base branch in hand, a new item may be
        // planned, and the taken ones still may not.
        let all = Candidates::beside(
            &items,
            &WorkHistory::default(),
            &policy,
            taken(&[("third", 7), ("first", 4), ("second", 5)]),
        );
        assert!(all.allowed.is_empty());
        assert_eq!(
            all.taken
                .iter()
                .map(|taken| taken.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
        assert_eq!(all.refuse("fresh", false, WorkKind::Feature), None);
        assert!(
            all.refuse("third", true, WorkKind::Feature)
                .unwrap()
                .contains("iteration 7")
        );

        // An item that is taken and set aside as well: what the planner
        // hears is that it is taken.
        let both = Candidates::beside(
            &items,
            &history(&[("first", 9)], None),
            &policy,
            taken(&[("first", 4)]),
        );
        assert!(
            both.refuse("first", true, WorkKind::Bug)
                .unwrap()
                .contains("iteration 4")
        );
    }

    #[test]
    fn items_that_are_not_open_are_passed_over() {
        let mut done = item("done", WorkKind::Bug, ItemSource::Regression, 1);
        done.status = ItemStatus::Done;
        let mut blocked = item("blocked", WorkKind::Bug, ItemSource::Regression, 1);
        blocked.status = ItemStatus::Blocked;
        let mut begun = item("begun", WorkKind::Feature, ItemSource::Ideation, 3);
        begun.status = ItemStatus::InProgress;
        let candidates = Candidates::of(
            &[done, blocked, begun],
            &WorkHistory::default(),
            &SelectionPolicy::default(),
        );
        assert_eq!(ids(&candidates), ["begun"]);
        assert_eq!(candidates.waiting, 0);
    }

    #[test]
    fn an_item_that_failed_often_enough_is_set_aside_until_it_is_released() {
        let policy = SelectionPolicy::default();
        let items = [
            item("hard", WorkKind::Bug, ItemSource::Regression, 1),
            item("easy", WorkKind::Feature, ItemSource::Ideation, 3),
        ];
        let once = Candidates::of(&items, &history(&[("hard", 1)], None), &policy);
        assert_eq!(ids(&once), ["hard"]);

        let twice = Candidates::of(&items, &history(&[("hard", 2)], None), &policy);
        assert_eq!(ids(&twice), ["easy"]);
        assert_eq!(
            twice.set_aside,
            [SetAside {
                id: "hard".into(),
                failures: 2
            }]
        );
        let refused = twice.refuse("hard", true, WorkKind::Bug).unwrap();
        assert!(
            refused.contains("set aside")
                && refused.contains("2 iterations")
                && refused.contains("treadmill backlog release hard")
                && refused.contains("Plan one of: easy"),
            "{refused}"
        );

        // A campaign can do without.
        let never = SelectionPolicy {
            item_max_attempts: 0,
            ..SelectionPolicy::default()
        };
        assert_eq!(
            ids(&Candidates::of(
                &items,
                &history(&[("hard", 99)], None),
                &never
            )),
            ["hard"]
        );
    }

    #[test]
    fn a_new_item_that_was_written_and_failed_before_is_set_aside_as_well() {
        // No iteration that failed leaves its item on the base branch. A
        // planner that writes the same one again is held to the count.
        let policy = SelectionPolicy::default();
        let record = history(&[("again", 2), ("once", 1)], None);
        let candidates = Candidates::of(&[], &record, &policy);
        assert!(candidates.allowed.is_empty());
        let refused = candidates
            .refuse("again", false, WorkKind::Feature)
            .unwrap();
        assert!(refused.contains("is set aside"), "{refused}");
        assert!(refused.contains("write a new item"), "{refused}");
        assert_eq!(candidates.refuse("once", false, WorkKind::Feature), None);
        assert!(
            candidates
                .describe()
                .contains("- `again`: 2 iterations failed")
        );
    }

    #[test]
    fn a_new_item_can_be_planned_only_when_nothing_on_the_base_branch_can() {
        let policy = SelectionPolicy::default();
        let items = [item("old", WorkKind::Feature, ItemSource::Ideation, 9)];
        let some = Candidates::of(&items, &WorkHistory::default(), &policy);
        let refused = some.refuse("new", false, WorkKind::Bug).unwrap();
        assert!(
            refused.contains("is new") && refused.contains("Plan one of: old"),
            "{refused}"
        );

        let none = Candidates::of(&[], &WorkHistory::default(), &policy);
        assert_eq!(none.refuse("new", false, WorkKind::Bug), None);

        // Only what is set aside is left: that is nothing.
        let aside = Candidates::of(&items, &history(&[("old", 2)], None), &policy);
        assert!(aside.allowed.is_empty());
        assert_eq!(aside.refuse("new", false, WorkKind::Bug), None);
        let refused = aside.refuse("old", true, WorkKind::Feature).unwrap();
        assert!(
            refused.contains("is set aside") && refused.contains("write a new item"),
            "{refused}"
        );
    }

    #[test]
    fn a_plan_cannot_get_past_the_order_by_rewriting_an_item_of_the_base_branch() {
        let policy = SelectionPolicy::default();
        // Three merges of docs in a row: docs stand back.
        let streak = history(&[], Some((WorkKind::Docs, 3)));
        let feature = item("feature", WorkKind::Feature, ItemSource::Ideation, 1);
        let candidates = Candidates::of(std::slice::from_ref(&feature), &streak, &policy);
        assert_eq!(candidates.refuse("feature", true, WorkKind::Feature), None);
        // The allowed item, said to be docs by the planner's tree.
        let refused = candidates.refuse("feature", true, WorkKind::Docs).unwrap();
        assert!(
            refused.contains("is of the kind \"feature\" on the base branch")
                && refused.contains("says \"docs\""),
            "{refused}"
        );

        // Nothing on the base branch is open. An item that is done or
        // blocked there is not made open by the planner's tree saying so.
        let mut done = item("done", WorkKind::Bug, ItemSource::Regression, 1);
        done.status = ItemStatus::Done;
        let mut blocked = item("blocked", WorkKind::Bug, ItemSource::Regression, 1);
        blocked.status = ItemStatus::Blocked;
        let none = Candidates::of(&[done, blocked], &WorkHistory::default(), &policy);
        assert!(none.allowed.is_empty());
        for id in ["done", "blocked"] {
            let refused = none.refuse(id, true, WorkKind::Bug).unwrap();
            assert!(
                refused.contains("is not open on the base branch")
                    && refused.contains("write a new item"),
                "{refused}"
            );
        }
        // A new item is what is left to plan.
        assert_eq!(none.refuse("new", false, WorkKind::Bug), None);
    }

    #[test]
    fn a_kind_that_was_merged_too_often_in_a_row_stands_back_for_other_work() {
        let policy = SelectionPolicy::default();
        let items = [
            item("words", WorkKind::Docs, ItemSource::Human, 1),
            item("work", WorkKind::Feature, ItemSource::Ideation, 9),
        ];
        let two = Candidates::of(&items, &history(&[], Some((WorkKind::Docs, 2))), &policy);
        assert_eq!(ids(&two), ["words"]);
        assert_eq!(two.held_back, None);

        let three = Candidates::of(&items, &history(&[], Some((WorkKind::Docs, 3))), &policy);
        assert_eq!(ids(&three), ["work"]);
        assert_eq!(three.held_back, Some(WorkKind::Docs));
        assert_eq!(three.waiting, 1);

        // Nothing else to do: the kind does not stand back for nothing.
        let alone = Candidates::of(
            &items[..1],
            &history(&[], Some((WorkKind::Docs, 3))),
            &policy,
        );
        assert_eq!(ids(&alone), ["words"]);

        // A new item of that kind is not what the limit is waiting for.
        let empty = Candidates::of(&[], &history(&[], Some((WorkKind::Docs, 3))), &policy);
        let refused = empty.refuse("more-words", false, WorkKind::Docs).unwrap();
        assert!(refused.contains("loop.kind_max_streak"), "{refused}");
        assert_eq!(empty.refuse("something", false, WorkKind::Feature), None);
    }

    #[test]
    fn kinds_that_move_the_work_forward_have_no_limit() {
        let policy = SelectionPolicy::default();
        let streak = history(&[], Some((WorkKind::Feature, 50)));
        assert_eq!(policy.held_back(&streak), None);
        let off = SelectionPolicy {
            kind_max_streak: 0,
            ..SelectionPolicy::default()
        };
        assert_eq!(
            off.held_back(&history(&[], Some((WorkKind::Docs, 50)))),
            None
        );
    }

    #[test]
    fn the_planner_is_told_what_it_may_choose_and_what_it_may_not() {
        let policy = SelectionPolicy::default();
        let items = [
            item("hard", WorkKind::Bug, ItemSource::Regression, 1),
            item("asked", WorkKind::Feature, ItemSource::Human, 2),
            item("idea", WorkKind::Feature, ItemSource::Ideation, 3),
        ];
        let text = Candidates::of(&items, &history(&[("hard", 2)], None), &policy).describe();
        assert!(
            text.contains("- `asked`: The work of asked (feature, priority 2, from human)"),
            "{text}"
        );
        assert!(text.contains("1 more open item has to wait"), "{text}");
        assert!(text.contains("- `hard`: 2 iterations failed"), "{text}");
        assert!(!text.contains("`idea`"), "{text}");

        let empty = Candidates::of(&[], &WorkHistory::default(), &policy).describe();
        assert!(
            empty.starts_with("No item on the base branch can be planned."),
            "{empty}"
        );
    }
}
