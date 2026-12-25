//! Being steered through the forge.
//!
//! A campaign can have a place at its forge where a person tells it to
//! rest: at GitHub an issue, and the signal is a label on it (see
//! [`treadmill_forge::ControlSignals`]). This module is what the engine
//! does about that. It is for the person who is not at the engine's
//! machine; whoever is uses `treadmill pause` and `treadmill stop`.
//!
//! # When the engine looks
//!
//! * before it starts an iteration,
//! * before it starts a phase or takes one up again,
//! * before it asks the forge to merge the change of an iteration.
//!
//! Those are the moments at which something begins that the person who
//! asked would rather not see begin. What is running is not cut short, so
//! the answer can take as long as a phase does.
//!
//! What follows a merge of the engine's own is not held back: the look at
//! the commit that landed, and the undoing of it when the base branch does
//! not pass the gates with it. A campaign that rested in the middle of
//! that would leave a base branch failing the gates for as long as it
//! rests, which is not what a request to rest asks for.
//!
//! # What a request comes to
//!
//! A wait without a deadline ([`WAIT_STOP`]), and not a pause. A pause is
//! ended with `treadmill resume` on the engine's machine; this is ended
//! where it was begun. The signal is a state and not an event: every tick
//! looks again, the campaign rests for as long as the signal is there, and
//! goes on by itself once it is gone. Nothing of it has to be remembered,
//! and an engine that dies in between finds everything it needs at the
//! forge.
//!
//! # A place that cannot be read
//!
//! Then the engine does not know whether it was asked to rest, and it
//! starts nothing: the tick fails between two phases, or the phase is let
//! go of, and the next tick asks again. A campaign whose stop switch is
//! broken does not run as if it had none.
//!
//! # The note
//!
//! The engine answers at the same place, with one note that it keeps up to
//! date ([`Forge::note_control`](treadmill_forge::Forge::note_control)): a
//! person who gives the signal sees there that it was taken, and from when.
//! The first look of every tick brings the note in line with what the look
//! found, so that a note an engine died before writing does not stay wrong.
//! A note that cannot be written is a warning. The rest does not depend on
//! it.
//!
//! A campaign that waits for a person to decide about a change starts
//! nothing, and so has nothing to look before. It looks all the same, once
//! a tick, for the note's sake alone: that wait can last for days, and
//! somebody who asks for rest in that time should read that they were
//! heard. Nothing depends on that look, so a place that cannot be read is
//! a warning there. Waits with a deadline are short, and the note follows
//! when they are over.

use treadmill_core::{
    CampaignState, Event, Timestamp, WAIT_RATE_LIMIT, WAIT_STOP, waits_for_a_person,
};
use treadmill_forge::{ControlPlace, ControlSignals, Forge as _};

use crate::error::EngineError;
use crate::names;
use crate::ports::PortError;
use crate::run::{Flow, MAX_NOTE_BYTES, Run, clip};
use crate::tick::Asked;

/// What a tick knows about the place the campaign is steered from.
#[derive(Debug, Default)]
pub(crate) struct Steering {
    /// The last look found no request to rest, and nothing has run since:
    /// the next thing is started without another look.
    pub(crate) clear: bool,
    /// What the note at that place says, as far as this tick has made
    /// sure: resting (`true`) or not held back (`false`).
    noted: Option<bool>,
    /// Where among the warnings of the tick the one about the note is, once
    /// there is one. A tick says it once, as it stood last.
    warned: Option<usize>,
}

/// Where the campaign stands, for a person who reads the note: what is
/// open, and where the engine goes on.
fn standing(state: &CampaignState) -> String {
    let mut lines: Vec<String> = state
        .open
        .values()
        .map(|iteration| match iteration.current_phase() {
            Some(phase) => format!(
                "Iteration {} is open and stays as it is. The engine goes on with its {phase} \
                 phase.",
                iteration.iter
            ),
            None => format!(
                "Iteration {} is open and all its phases are over. The engine goes on by \
                 closing it.",
                iteration.iter
            ),
        })
        .collect();
    if lines.is_empty() {
        lines.push(format!(
            "No iteration is open. The next one is iteration {}.",
            state.next_iter
        ));
    }
    // The campaign waits for somebody else as well.
    if state
        .waits
        .iter()
        .any(|(iter, wait)| !state.open.contains_key(iter) && waits_for_a_person(&wait.reason))
    {
        lines.push(
            "A change of an earlier iteration waits for a person as well, and no iteration \
             starts in its place before that is decided either."
                .to_owned(),
        );
    }
    lines.join(" ")
}

/// A time for a person: to the second, `2026-12-11T15:00:00Z`.
fn to_the_second(at: Timestamp) -> String {
    let text = at.to_rfc3339();
    match text.split_once('.') {
        Some((whole, _)) => format!("{whole}Z"),
        None => text,
    }
}

/// The note for a campaign that was asked to rest at `place`. `since` is
/// when it began to rest for that. A campaign that was waiting for
/// something else when it was asked has no such moment on record.
fn resting_note(
    campaign: &str,
    place: &ControlPlace,
    since: Option<Timestamp>,
    standing: &str,
) -> String {
    let signal = &place.stop_signal;
    let since = since.map_or_else(String::new, |since| format!(" at {}", to_the_second(since)));
    format!(
        "## Treadmill campaign `{campaign}`\n\n**Resting.** The engine found {signal} \
         here{since} and starts nothing while it is there: no iteration, no phase, no merge of \
         a change.\n\n{standing}\n\nTake {signal} off and the engine goes on at its next \
         tick. Nobody has to resume it.\n\nThe engine keeps this comment up to date.\n"
    )
}

/// The note for a campaign that nothing holds back at `place`.
fn free_note(campaign: &str, place: &ControlPlace) -> String {
    let signal = &place.stop_signal;
    format!(
        "## Treadmill campaign `{campaign}`\n\n**Not held back from here.** The engine did not \
         find {signal} here when it last looked.\n\nTo make the engine rest, put {signal} on \
         this issue. The engine looks before it starts an iteration, before it starts a phase \
         and before it merges a change. What is running at that moment is finished first, and \
         what follows a merge (the look at the base branch, and undoing the merge when it broke \
         something) is not held back.\n\nTo let the engine go on, take {signal} off.\n\nThe \
         engine keeps this comment up to date. Whether the campaign runs at all is not decided \
         here: `treadmill status` on the engine's machine tells.\n"
    )
}

impl Run<'_, '_> {
    /// Looks whether the campaign was asked to rest, before something is
    /// started between two phases. Returns true when it now waits (for
    /// the person who asked, or for a forge that takes no more requests)
    /// and nothing may be started; the top of the tick's loop has the word.
    ///
    /// # Errors
    ///
    /// Returns an error when the forge cannot say. Nothing is started then
    /// either: the tick ends, and the next one asks again.
    pub(crate) fn held_back(&mut self) -> Result<bool, EngineError> {
        if self.steering.clear {
            return Ok(false);
        }
        let asked = self
            .forge_between()
            .and_then(|forge| Ok(forge.control_signals()?));
        match self.unless_limited(asked)? {
            Asked::Answer(signals) if signals.stop => {
                // The note is written by the look that follows from the
                // top of the loop, which has the time of this record.
                self.record(&Event::WaitSet {
                    until: None,
                    reason: WAIT_STOP.to_owned(),
                    iter: None,
                })?;
                Ok(true)
            }
            Asked::Answer(signals) => {
                self.steering.clear = true;
                self.note_control(&signals);
                Ok(false)
            }
            Asked::LimitedUntil(until) => {
                self.record(&Event::WaitSet {
                    until: Some(until),
                    reason: WAIT_RATE_LIMIT.to_owned(),
                    iter: None,
                })?;
                Ok(true)
            }
        }
    }

    /// Looks again for a campaign that rests because it was asked to, and
    /// says whether it may go on.
    ///
    /// # Errors
    ///
    /// Returns an error when the forge cannot say. The campaign rests on.
    pub(crate) fn stop_is_lifted(&mut self) -> Result<bool, EngineError> {
        let signals = self.forge_between()?.control_signals()?;
        self.note_control(&signals);
        self.steering.clear = !signals.stop;
        Ok(!signals.stop)
    }

    /// Looks for the note's sake, in a tick that starts nothing because
    /// the campaign waits for a person anyway. Nothing depends on the
    /// answer: a place that cannot be read is a warning of the tick.
    pub(crate) fn glance_at_the_signals(&mut self) {
        let asked = self
            .forge_between()
            .and_then(|forge| Ok(forge.control_signals()?));
        match asked {
            Ok(signals) => self.note_control(&signals),
            Err(error) => {
                // A forge out of requests says nothing about the place, and
                // neither does an engine that was told to stop.
                let limited = matches!(
                    error,
                    EngineError::Forge(treadmill_forge::ForgeError::RateLimited { .. })
                );
                let interrupted = matches!(
                    &error,
                    EngineError::Forge(error) if error.is_interruption()
                );
                if !limited && !interrupted {
                    self.warn_of_steering(format!(
                        "the place the campaign is steered from could not be read: {error}"
                    ));
                }
            }
        }
    }

    /// Lets go of a phase at the last moment before something is done that
    /// a request to rest is meant to prevent. The phase is taken up again
    /// when the request is taken back.
    pub(crate) fn unless_asked_to_rest(&self) -> Result<(), Flow> {
        let signals = self.forge()?.control_signals()?;
        if !signals.stop {
            return Ok(());
        }
        let place = signals.place.as_ref();
        Err(Flow::Wait {
            until: None,
            reason: WAIT_STOP,
            note: clip(
                &format!(
                    "the campaign was asked to rest: {} is on {}",
                    place.map_or("a request", |place| place.stop_signal.as_str()),
                    place.map_or("the forge", |place| place.name.as_str()),
                ),
                MAX_NOTE_BYTES,
            ),
        })
    }

    /// Makes the note at the place the campaign is steered from say what
    /// the look just found, unless this tick has made sure of that
    /// already. A note that cannot be written is a warning of the tick.
    fn note_control(&mut self, signals: &ControlSignals) {
        let Some(place) = &signals.place else {
            return;
        };
        if self.steering.noted == Some(signals.stop) {
            return;
        }
        let Some(campaign) = self.loaded.as_ref().map(|loaded| loaded.campaign.clone()) else {
            return;
        };
        let body = if signals.stop {
            // The rest began with the record of the wait, and the note
            // says the same time whichever tick writes it. A note without
            // a time says the same in every tick as well.
            let since = self
                .state()
                .wait
                .as_ref()
                .filter(|wait| wait.reason == WAIT_STOP)
                .map(|wait| wait.since);
            resting_note(&campaign, place, since, &standing(self.state()))
        } else {
            free_note(&campaign, place)
        };
        let written = self
            .forge_between()
            .map_err(|error| error.to_string())
            .and_then(|forge| {
                forge
                    .note_control(&names::control_marker(&campaign), &body)
                    .map_err(|error| {
                        if error.is_interruption() {
                            String::new()
                        } else {
                            PortError::from_error(&error).message
                        }
                    })
            });
        match written {
            Ok(()) => self.steering.noted = Some(signals.stop),
            // The engine was asked to stop in the middle of it.
            Err(error) if error.is_empty() => {}
            Err(error) => self.warn_of_steering(format!(
                "the engine's note on {} could not be written: {error}",
                place.name
            )),
        }
    }

    /// A tick says once what did not work at the place the campaign is
    /// steered from, as it stood last.
    fn warn_of_steering(&mut self, warning: String) {
        let warning = clip(&warning, MAX_NOTE_BYTES);
        let said = self
            .steering
            .warned
            .and_then(|at| self.floor.warnings.get_mut(at));
        if let Some(said) = said {
            *said = warning;
        } else {
            self.steering.warned = Some(self.floor.warnings.len());
            self.floor.warnings.push(warning);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place() -> ControlPlace {
        ControlPlace {
            name: "issue #12 of acme/widgets".to_owned(),
            stop_signal: "the label `treadmill:stop`".to_owned(),
        }
    }

    #[test]
    fn the_notes_say_what_was_found_and_what_a_person_can_do() {
        let since = Timestamp::parse_rfc3339("2026-12-11T15:00:00.123456Z").unwrap();
        let resting = resting_note(
            "trpg-engine",
            &place(),
            Some(since),
            "No iteration is open. The next one is iteration 8.",
        );
        assert!(resting.starts_with("## Treadmill campaign `trpg-engine`\n\n**Resting.**"));
        assert!(resting.contains("found the label `treadmill:stop` here at 2026-12-11T15:00:00Z"));
        assert!(resting.contains("The next one is iteration 8."));
        assert!(resting.contains("Take the label `treadmill:stop` off"));

        // A campaign that was waiting for something else when it was asked
        // has no moment to name, and the note has nothing in it that
        // changes from one tick to the next.
        let heard = resting_note("trpg-engine", &place(), None, "No iteration is open.");
        assert!(heard.contains("found the label `treadmill:stop` here and starts nothing"));
        assert!(!heard.contains("2026"));

        let free = free_note("trpg-engine", &place());
        assert!(free.contains("**Not held back from here.**"));
        assert!(free.contains("put the label `treadmill:stop` on this issue"));
        // The note that is written tick after tick has nothing in it that
        // changes from one tick to the next, so that it is written once.
        assert_eq!(free, free_note("trpg-engine", &place()));
        assert!(!free.contains("2026"));
    }
}
