//! What the engine writes at a forge, with credentials taken out.
//!
//! A description, a comment or a reason for closing is put together from
//! what agents and tools said: the report an agent wrote, the last lines of
//! a gate that failed. A program that prints the key it was refused with is
//! all it takes for that key to stand in a pull request, where everybody
//! who reads the repository reads it too.
//!
//! [`Masked`] stands between the engine and its forge. Every text on its
//! way out goes through [`treadmill_core::mask_secrets`]; there is no
//! other way from the engine's phases to a forge, so a text that is added
//! later is covered without anybody thinking of it. Names the engine makes
//! up itself (branches, markers) are passed as they are.

use std::borrow::Cow;

use treadmill_core::mask_secrets;
use treadmill_forge::{
    Change, ChangeId, ChangeSpec, CheckSummary, ControlSignals, Forge, ForgeError, MergeRequest,
    MergeResult,
};

/// A forge that is sent no credential the engine can tell.
pub(crate) struct Masked<'a> {
    forge: &'a dyn Forge,
    /// Values the engine was trusted with.
    known: Vec<Vec<u8>>,
}

impl<'a> Masked<'a> {
    pub(crate) fn new(forge: &'a dyn Forge, known: &[Vec<u8>]) -> Self {
        Self {
            forge,
            known: known.to_vec(),
        }
    }

    fn masked<'t>(&self, text: &'t str) -> Cow<'t, str> {
        let known: Vec<&[u8]> = self.known.iter().map(Vec::as_slice).collect();
        mask_secrets(text, &known).map_or(Cow::Borrowed(text), Cow::Owned)
    }
}

impl Forge for Masked<'_> {
    fn kind(&self) -> &'static str {
        self.forge.kind()
    }

    fn find_change(&self, head: &str) -> Result<Option<Change>, ForgeError> {
        self.forge.find_change(head)
    }

    fn open_change(&self, spec: &ChangeSpec) -> Result<Change, ForgeError> {
        self.forge.open_change(&ChangeSpec {
            head: spec.head.clone(),
            base: spec.base.clone(),
            title: self.masked(&spec.title).into_owned(),
            body: self.masked(&spec.body).into_owned(),
            draft: spec.draft,
        })
    }

    fn set_draft(&self, id: &ChangeId, draft: bool) -> Result<(), ForgeError> {
        self.forge.set_draft(id, draft)
    }

    fn checks(&self, id: &ChangeId) -> Result<CheckSummary, ForgeError> {
        self.forge.checks(id)
    }

    fn merge(&self, id: &ChangeId, request: &MergeRequest) -> Result<MergeResult, ForgeError> {
        self.forge.merge(
            id,
            &MergeRequest {
                expected_head: request.expected_head.clone(),
                message: self.masked(&request.message).into_owned(),
            },
        )
    }

    fn close(&self, id: &ChangeId, reason: &str) -> Result<(), ForgeError> {
        self.forge.close(id, &self.masked(reason))
    }

    fn upsert_comment(&self, id: &ChangeId, marker: &str, body: &str) -> Result<(), ForgeError> {
        self.forge.upsert_comment(id, marker, &self.masked(body))
    }

    fn flag(&self, id: &ChangeId) -> Result<(), ForgeError> {
        self.forge.flag(id)
    }

    fn control_signals(&self) -> Result<ControlSignals, ForgeError> {
        self.forge.control_signals()
    }

    fn note_control(&self, marker: &str, body: &str) -> Result<(), ForgeError> {
        self.forge.note_control(marker, &self.masked(body))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use std::cell::RefCell;

    use treadmill_core::{MASKED_LINE, MASKED_REST};
    use treadmill_forge::ChangeState;
    use treadmill_git::Oid;

    use super::*;

    /// A forge that writes down every text it is given.
    #[derive(Default)]
    struct Recorder {
        got: RefCell<Vec<(&'static str, String)>>,
    }

    impl Recorder {
        fn note(&self, what: &'static str, text: &str) {
            self.got.borrow_mut().push((what, text.to_owned()));
        }
    }

    impl Forge for Recorder {
        fn kind(&self) -> &'static str {
            "recorder"
        }

        fn find_change(&self, head: &str) -> Result<Option<Change>, ForgeError> {
            self.note("find", head);
            Ok(None)
        }

        fn open_change(&self, spec: &ChangeSpec) -> Result<Change, ForgeError> {
            self.note("head", &spec.head);
            self.note("base", &spec.base);
            self.note("title", &spec.title);
            self.note("body", &spec.body);
            Ok(Change {
                id: ChangeId::new("1"),
                head: spec.head.clone(),
                base: spec.base.clone(),
                title: spec.title.clone(),
                draft: spec.draft,
                state: ChangeState::Open,
                head_commit: None,
                held: false,
                flagged: false,
                url: None,
            })
        }

        fn set_draft(&self, _: &ChangeId, _: bool) -> Result<(), ForgeError> {
            Ok(())
        }

        fn checks(&self, _: &ChangeId) -> Result<CheckSummary, ForgeError> {
            Ok(CheckSummary::default())
        }

        fn merge(&self, _: &ChangeId, request: &MergeRequest) -> Result<MergeResult, ForgeError> {
            self.note("message", &request.message);
            Ok(MergeResult::Merged {
                commit: Some(request.expected_head.clone()),
            })
        }

        fn close(&self, _: &ChangeId, reason: &str) -> Result<(), ForgeError> {
            self.note("reason", reason);
            Ok(())
        }

        fn upsert_comment(&self, _: &ChangeId, marker: &str, body: &str) -> Result<(), ForgeError> {
            self.note("marker", marker);
            self.note("comment", body);
            Ok(())
        }

        fn flag(&self, _: &ChangeId) -> Result<(), ForgeError> {
            Ok(())
        }

        fn control_signals(&self) -> Result<ControlSignals, ForgeError> {
            Ok(ControlSignals::default())
        }

        fn note_control(&self, marker: &str, body: &str) -> Result<(), ForgeError> {
            self.note("control marker", marker);
            self.note("control note", body);
            Ok(())
        }
    }

    // Put together here, so that this file holds nothing of the shape.
    fn token() -> String {
        format!("{}{}", ["gh", "p_"].concat(), "a".repeat(36))
    }

    fn key() -> String {
        format!("{} PRIVATE KEY-----", ["-----BEGIN", " EC"].concat())
    }

    const ENTRUSTED: &str = "the-value-of-an-api-key-0123456789";

    fn all_calls(forge: &dyn Forge, text: &dyn Fn(&str) -> String) -> Oid {
        let id = ChangeId::new("1");
        let head: Oid = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        forge
            .open_change(&ChangeSpec {
                head: "treadmill/i000001".to_owned(),
                base: "main".to_owned(),
                title: text("title"),
                body: text("body"),
                draft: true,
            })
            .unwrap();
        forge
            .upsert_comment(&id, "<!-- marker -->", &text("comment"))
            .unwrap();
        forge.close(&id, &text("reason")).unwrap();
        forge
            .note_control("<!-- control -->", &text("control note"))
            .unwrap();
        let merged = forge
            .merge(
                &id,
                &MergeRequest {
                    expected_head: head.clone(),
                    message: text("message"),
                },
            )
            .unwrap();
        assert_eq!(
            merged,
            MergeResult::Merged {
                commit: Some(head.clone())
            }
        );
        head
    }

    #[test]
    fn no_text_reaches_the_forge_with_a_credential_in_it() {
        let texts = [
            "title",
            "body",
            "comment",
            "reason",
            "control note",
            "message",
        ];
        let known = vec![ENTRUSTED.as_bytes().to_vec()];

        // A token, a value the engine was trusted with and a private key,
        // each in every text the engine sends.
        for (secret, replaced) in [
            (token(), MASKED_LINE),
            (ENTRUSTED.to_owned(), MASKED_LINE),
            (key(), MASKED_REST),
        ] {
            let recorder = Recorder::default();
            let forge = Masked::new(&recorder, &known);
            all_calls(&forge, &|what| {
                format!("the {what}\nfailed with {secret}\nand went on")
            });
            let got = recorder.got.borrow();
            for what in texts {
                let (_, text) = got.iter().find(|(name, _)| *name == what).unwrap();
                assert!(!text.contains(&secret), "{what}: {text}");
                assert!(
                    text.starts_with(&format!("the {what}\n{replaced}")),
                    "{what}: {text}"
                );
            }
            assert!(
                got.iter().all(|(_, text)| !text.contains(&secret)),
                "{got:?}"
            );
        }

        // A text without one arrives as it was written, and so do the
        // names the engine makes up.
        let recorder = Recorder::default();
        let forge = Masked::new(&recorder, &known);
        all_calls(&forge, &|what| format!("the {what}\nwent well\n"));
        assert_eq!(forge.kind(), "recorder");
        assert_eq!(forge.find_change("treadmill/i000001").unwrap(), None);
        let got = recorder.got.borrow();
        for what in texts {
            let (_, text) = got.iter().find(|(name, _)| *name == what).unwrap();
            assert_eq!(text, &format!("the {what}\nwent well\n"));
        }
        for (what, name) in [
            ("head", "treadmill/i000001"),
            ("base", "main"),
            ("marker", "<!-- marker -->"),
            ("control marker", "<!-- control -->"),
            ("find", "treadmill/i000001"),
        ] {
            assert!(got.contains(&(what, name.to_owned())), "{what}: {got:?}");
        }

        // A forge that is asked without the layer gets what it is given:
        // the layer is what takes the credential out.
        let recorder = Recorder::default();
        all_calls(&recorder, &|what| format!("the {what} {}", token()));
        assert!(
            recorder
                .got
                .borrow()
                .iter()
                .any(|(_, text)| text.contains(&token()))
        );
    }
}
