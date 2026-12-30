//! Telling a person, through a webhook, that the campaign needs them.
//!
//! The address is a secret of the machine the engine runs on, not a
//! setting of the repository: whoever has it can post to the channel
//! behind it. So it is read from the environment
//! (`TREADMILL_WEBHOOK_URL`) and never from `treadmill.toml`, and it is
//! never printed, not even in an error. When the variable is not set,
//! nothing is sent and nothing is said about it.
//!
//! What is sent is one JSON object with a `text` a person can read, which
//! is also what chat services expect of an incoming webhook, and fields a
//! program can act on.

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use treadmill_core::{Event, HaltReason, IterationOutcome, Timestamp};
use treadmill_forge::ForgeError;
use treadmill_forge::http::{CurlOptions, CurlTransport, Method, Request, Transport};
use treadmill_proc::Cancel;

use crate::commands::describe_halt;

/// The variable that holds the address.
pub(crate) const WEBHOOK_ENV: &str = "TREADMILL_WEBHOOK_URL";

/// Something a person should hear of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Alert {
    /// `halted`, `stalled`, `escalated`, `reverted`, `broken`, `deadman`
    /// or `recovered`.
    pub(crate) kind: &'static str,
    /// The iteration it is about, when it is about one.
    pub(crate) iter: Option<u64>,
    /// What happened and what to do, in a sentence or two.
    pub(crate) text: String,
}

impl Alert {
    /// What a person should hear of when `event` is recorded, if anything.
    ///
    /// These are the moments the engine hands something over: it stopped
    /// the campaign, it left a change to a person, or it merged something
    /// that broke the base branch. A campaign a person stopped is no news
    /// to that person. The one thing said about a campaign that goes on is
    /// that it goes nowhere.
    pub(crate) fn of(event: &Event) -> Option<Self> {
        match event {
            Event::CampaignHalted {
                reason: HaltReason::Operator { .. },
            } => None,
            Event::CampaignHalted { reason } => Some(Self {
                kind: "halted",
                iter: None,
                text: format!(
                    "The campaign is halted: {}. It does nothing until somebody looks into it \
                     and runs `treadmill resume`.",
                    describe_halt(reason)
                ),
            }),
            Event::CampaignStalled { merged } => Some(Self {
                kind: "stalled",
                iter: None,
                text: format!(
                    "The last {merged} merged iterations made none of the campaign's ratcheted \
                     metrics better. The campaign goes on. Look at what it does: the mission \
                     may be fulfilled, or it may need another direction."
                ),
            }),
            Event::IterationFinished { iter, outcome } => {
                let (kind, text) = match outcome {
                    IterationOutcome::Escalated => (
                        "escalated",
                        format!(
                            "Iteration {iter} is left to a person: its change waits to be \
                             merged or turned down."
                        ),
                    ),
                    IterationOutcome::Reverted => (
                        "reverted",
                        format!(
                            "The merge of iteration {iter} broke the base branch and was \
                             undone."
                        ),
                    ),
                    IterationOutcome::Broken => (
                        "broken",
                        format!(
                            "The merge of iteration {iter} left the base branch broken, or it \
                             could not be checked, and the merge was not undone. The campaign \
                             rests until somebody has looked."
                        ),
                    ),
                    _ => return None,
                };
                Some(Self {
                    kind,
                    iter: Some(*iter),
                    text,
                })
            }
            _ => None,
        }
    }
}

/// Where alerts go.
#[derive(Debug)]
pub(crate) struct Webhook {
    url: String,
    transport: CurlTransport,
}

impl Webhook {
    /// The webhook `address` names, sending through files below
    /// `scratch`. `None` when there is no address.
    pub(crate) fn to(address: Option<&OsStr>, scratch: &Path, cancel: Cancel) -> Option<Self> {
        let url = address?.to_str()?.trim();
        if url.is_empty() {
            return None;
        }
        let options = CurlOptions {
            // A person waits for nothing here, and neither should a tick.
            connect_timeout: Duration::from_secs(10),
            timeout: Duration::from_secs(20),
            max_response_bytes: 64 * 1024,
            ..CurlOptions::new(scratch)
        };
        Some(Self {
            url: url.to_owned(),
            transport: CurlTransport::new(options, cancel),
        })
    }

    /// Sends one alert of the campaign `campaign`.
    ///
    /// # Errors
    ///
    /// Says why it did not arrive, in words that do not hold the address.
    pub(crate) fn send(&self, campaign: &str, at: Timestamp, alert: &Alert) -> Result<(), String> {
        let body = json!({
            "text": format!("[treadmill {campaign}] {}", alert.text),
            "source": "treadmill",
            "campaign": campaign,
            "kind": alert.kind,
            "iter": alert.iter,
            "at": at,
        });
        let request = Request {
            method: Method::Post,
            url: self.url.clone(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            authorization: None,
            body: Some(body.to_string().into_bytes()),
        };
        match self.transport.send(&request) {
            Ok(response) if (200..300).contains(&response.status) => Ok(()),
            Ok(response) => Err(format!(
                "the webhook answered {} to the alert {:?}",
                response.status, alert.kind
            )),
            // The error is not repeated: it may hold the address.
            Err(ForgeError::InvalidRequest(_)) => Err(format!(
                "the address in {WEBHOOK_ENV} is not one an alert can be sent to; it has to \
                 begin with https://"
            )),
            Err(_) => Err(format!(
                "the webhook gave no answer to the alert {:?}",
                alert.kind
            )),
        }
    }
}

/// What the watchdog remembers of the alerts it sent, so that the same
/// trouble is not told every time it looks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Told {
    /// The kinds of trouble that were told, joined.
    pub(crate) about: String,
    /// When they were last told.
    pub(crate) last_at: Timestamp,
    /// How often they were told.
    pub(crate) times: u32,
}

/// How often the same trouble is told at most.
pub(crate) const MOST_TIMES: u32 = 6;

/// How long to wait after the `times`-th telling before the next: an
/// hour, then two, four, eight, and a day from then on.
pub(crate) fn pause_after(times: u32) -> Duration {
    let hours = 1_u64 << times.saturating_sub(1).min(5);
    Duration::from_secs(hours.min(24) * 3_600)
}

/// What the watchdog does about its findings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Telling {
    /// Tell of the trouble.
    Tell,
    /// The trouble was told and it is not time to tell it again.
    Hold,
    /// There was trouble and there is none now: say so, once.
    AllClear,
    /// There is nothing to tell.
    Nothing,
}

/// Decides what to tell. `about` is the kinds of trouble found now, joined,
/// and empty when there is none.
pub(crate) fn telling(told: Option<&Told>, about: &str, now: Timestamp) -> Telling {
    match (told, about.is_empty()) {
        (None, true) => Telling::Nothing,
        (Some(_), true) => Telling::AllClear,
        (None, false) => Telling::Tell,
        (Some(told), false) if told.about != about => Telling::Tell,
        (Some(told), false) => {
            let due = told.last_at.checked_add(pause_after(told.times));
            if told.times < MOST_TIMES && due.is_some_and(|due| now >= due) {
                Telling::Tell
            } else {
                Telling::Hold
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hours: u64) -> Timestamp {
        Timestamp::UNIX_EPOCH
            .checked_add(Duration::from_secs(hours * 3_600))
            .unwrap()
    }

    #[test]
    fn what_the_engine_hands_over_is_worth_an_alert_and_nothing_else_is() {
        let halted = Alert::of(&Event::CampaignHalted {
            reason: HaltReason::Breaker {
                consecutive_failures: 3,
            },
        })
        .unwrap();
        assert_eq!((halted.kind, halted.iter), ("halted", None));
        assert!(
            halted
                .text
                .starts_with("The campaign is halted: circuit breaker, after 3 failed"),
            "{}",
            halted.text
        );
        assert_eq!(
            Alert::of(&Event::CampaignHalted {
                reason: HaltReason::Operator {
                    note: "enough".to_owned()
                },
            }),
            None
        );
        for (outcome, kind) in [
            (IterationOutcome::Escalated, Some("escalated")),
            (IterationOutcome::Reverted, Some("reverted")),
            (IterationOutcome::Broken, Some("broken")),
            (IterationOutcome::Merged, None),
            (IterationOutcome::Rejected, None),
            (IterationOutcome::Abandoned, None),
        ] {
            let alert = Alert::of(&Event::IterationFinished { iter: 7, outcome });
            assert_eq!(alert.as_ref().map(|alert| alert.kind), kind);
            if let Some(alert) = alert {
                assert_eq!(alert.iter, Some(7));
                assert!(
                    alert.text.to_lowercase().contains("iteration 7"),
                    "{}",
                    alert.text
                );
            }
        }
        let stalled = Alert::of(&Event::CampaignStalled { merged: 10 }).unwrap();
        assert_eq!((stalled.kind, stalled.iter), ("stalled", None));
        assert!(stalled.text.starts_with("The last 10 merged iterations"));
        assert_eq!(
            Alert::of(&Event::WaitCleared {
                iter: None,
                change: None
            }),
            None
        );
    }

    #[test]
    fn the_same_trouble_is_told_again_at_longer_and_longer_intervals_and_then_no_more() {
        assert_eq!(telling(None, "", at(0)), Telling::Nothing);
        assert_eq!(telling(None, "halted", at(0)), Telling::Tell);
        let told = |times: u32, last: u64| Told {
            about: "halted".to_owned(),
            last_at: at(last),
            times,
        };
        // Told once at hour 0: again after an hour, not before.
        assert_eq!(telling(Some(&told(1, 0)), "halted", at(0)), Telling::Hold);
        assert_eq!(telling(Some(&told(1, 0)), "halted", at(1)), Telling::Tell);
        // Told twice, the second time at hour 1: again two hours later.
        assert_eq!(telling(Some(&told(2, 1)), "halted", at(2)), Telling::Hold);
        assert_eq!(telling(Some(&told(2, 1)), "halted", at(3)), Telling::Tell);
        assert_eq!(pause_after(3), Duration::from_secs(4 * 3_600));
        assert_eq!(pause_after(4), Duration::from_secs(8 * 3_600));
        assert_eq!(pause_after(5), Duration::from_secs(16 * 3_600));
        assert_eq!(pause_after(6), Duration::from_secs(24 * 3_600));
        assert_eq!(pause_after(60), Duration::from_secs(24 * 3_600));
        // After so many times it has been said.
        assert_eq!(
            telling(Some(&told(MOST_TIMES, 0)), "halted", at(9_999)),
            Telling::Hold
        );
        // Other trouble is news at once.
        assert_eq!(
            telling(Some(&told(MOST_TIMES, 0)), "silent", at(0)),
            Telling::Tell
        );
        // And so is its end, once.
        assert_eq!(telling(Some(&told(3, 0)), "", at(0)), Telling::AllClear);
    }

    #[test]
    fn without_an_address_there_is_no_webhook() {
        let dir = tempfile::tempdir().unwrap();
        for address in [None, Some(OsStr::new("")), Some(OsStr::new("  "))] {
            assert!(Webhook::to(address, dir.path(), Cancel::new()).is_none());
        }
        // An address that cannot be used is refused without being shown.
        let secret = "ftp://example.invalid/hook/very-secret";
        let webhook = Webhook::to(Some(OsStr::new(secret)), dir.path(), Cancel::new()).unwrap();
        let alert = Alert {
            kind: "halted",
            iter: None,
            text: "x".to_owned(),
        };
        let refused = webhook.send("demo", at(0), &alert).unwrap_err();
        assert!(!refused.contains("very-secret"), "{refused}");
        assert!(refused.contains(WEBHOOK_ENV), "{refused}");
    }
}
