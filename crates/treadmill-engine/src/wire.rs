//! The way from the engine's own agent to a model server: `curl`.
//!
//! The agent crate asks through an interface and knows no transport; the
//! forge crate has one that runs the system's `curl`, for the reasons in
//! section 9.1 of the architecture plan. [`CurlWire`] joins the two.

use treadmill_agent::{Wire, WireAnswer, WireCall, WireError};
use treadmill_forge::ForgeError;
use treadmill_forge::http::{CurlOptions, CurlTransport, Method, Request, Secret, Transport as _};
use treadmill_proc::Cancel;

/// Sends the requests of an `openai-compat` executor with `curl`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CurlWire;

impl Wire for CurlWire {
    fn post(&self, call: &WireCall<'_>, cancel: &Cancel) -> Result<WireAnswer, WireError> {
        let options = CurlOptions {
            timeout: call.timeout,
            max_response_bytes: call.max_answer_bytes,
            stall: call.stall,
            plain_http: call.plain_http,
            ..CurlOptions::new(call.scratch)
        };
        let request = Request {
            method: Method::Post,
            url: call.url.to_owned(),
            headers: vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                (
                    "Accept".to_owned(),
                    "application/json, text/event-stream".to_owned(),
                ),
            ],
            authorization: call.key.map(|key| Secret::new(format!("Bearer {key}"))),
            body: Some(call.body.to_vec()),
        };
        match CurlTransport::new(options, cancel.clone()).send(&request) {
            Ok(response) => Ok(WireAnswer {
                status: response.status,
                retry_after: response.header("retry-after").map(str::to_owned),
                body: response.body,
            }),
            Err(ForgeError::Interrupted) => Err(WireError::Cancelled),
            Err(ForgeError::InvalidRequest(reason)) => Err(WireError::Invalid(reason)),
            Err(ForgeError::Unreachable { reason }) => Err(WireError::Unreachable(reason)),
            Err(other) => Err(WireError::Unreachable(other.to_string())),
        }
    }
}
