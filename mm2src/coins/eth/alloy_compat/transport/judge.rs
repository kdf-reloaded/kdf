//! What the answer of a node to one request is to the caller and to the node's record (CRD ch.35 R35.1.8; status note
//! of 2026-12-16 after T35.47, item (b)), and the report of one exchange.

use super::{NodeAnswer, NodeFailure};
use crate::eth::alloy_compat::node_set::NodePlace;
use crate::node_health::{classify_http, classify_json_rpc, json_rpc_error_of_http, undecodable_answer, AnswerTo,
                         FailureReason, JsonRpcError, NodeFailure as HealthFailure};
use alloy::rpc::json_rpc::{ErrorPayload, ResponsePacket, ResponsePayload};
use common::now_float;

/// What an answer says about the node that gave it.
pub(super) enum Verdict {
    /// The node gave a result.
    Result,
    /// The answer is about the request and says nothing against the node.
    AboutRequest,
    Failure(HealthFailure),
}

/// An answer of a node, judged.
pub(super) struct Judged {
    /// What the caller of the request gets.
    pub(super) outcome: Result<ResponsePacket, NodeFailure>,
    pub(super) verdict: Verdict,
    /// The node definitely refused the request (item (c)): a JSON-RPC error that is no failure of the node, or a 4xx
    /// status other than 408 and 429 that names no time to wait.
    pub(super) refusal: bool,
    /// The status of an answer that failed by its status alone: outside 2xx, with no JSON-RPC error in its body that is
    /// handed on (CRD ch.35, status note of 2026-12-23 after T35.62, item 2). `None` for every other answer and for no
    /// answer.
    pub(super) bare_failure_status: Option<http::StatusCode>,
}

impl Judged {
    /// The connection failed before an answer came. `text` is scrubbed of the node's URL.
    pub(super) fn unreachable(text: String) -> Judged {
        Judged {
            outcome: Err(NodeFailure::Transport(text)),
            verdict: Verdict::Failure(HealthFailure::new(FailureReason::Unreachable)),
            refusal: false,
            bare_failure_status: None,
        }
    }

    /// No answer came within the bound of the exchange.
    pub(super) fn silent() -> Judged {
        Judged {
            outcome: Err(NodeFailure::Cutoff),
            verdict: Verdict::Failure(HealthFailure::new(FailureReason::Timeout)),
            refusal: false,
            bare_failure_status: None,
        }
    }
}

/// Judges `answer`. `to` says whether it answers an ordinary request or the check of the node (R64.3 items 3 and 5).
pub(super) fn judge(answer: &NodeAnswer, is_batch: bool, to: AnswerTo) -> Judged {
    let NodeAnswer {
        status,
        retry_after,
        body,
    } = answer;
    let about = |failure: Option<HealthFailure>| failure.map_or(Verdict::AboutRequest, Verdict::Failure);
    let is_refusal =
        |payload: &ErrorPayload| classify_json_rpc(payload.code, &payload.message, AnswerTo::Request).is_none();
    if status.is_success() {
        let outcome = decode_answer(body, is_batch);
        let (verdict, refusal) = match &outcome {
            Ok(_) => (Verdict::Result, false),
            Err(NodeFailure::JsonRpc { payload, .. }) => {
                let failure = classify_json_rpc(payload.code, &payload.message, to);
                (about(failure), is_refusal(payload))
            },
            Err(_) => (Verdict::Failure(undecodable_answer(to)), false),
        };
        return Judged {
            outcome,
            verdict,
            refusal,
            bare_failure_status: None,
        };
    }
    let (code, retry_after) = (status.as_u16(), retry_after.as_deref());
    let verdict = about(classify_http(code, retry_after, body, now_float(), to));
    match json_rpc_error_of_http(code, retry_after, body) {
        Some(error) => {
            let payload = error_payload(error);
            Judged {
                refusal: is_refusal(&payload),
                outcome: Err(NodeFailure::JsonRpc {
                    payload,
                    http_status: Some(*status),
                }),
                verdict,
                bare_failure_status: None,
            }
        },
        None => Judged {
            outcome: Err(NodeFailure::Transport(format!("HTTP {status}"))),
            verdict,
            refusal: status.is_client_error() && !matches!(code, 408 | 429) && retry_after.is_none(),
            bare_failure_status: Some(*status),
        },
    }
}

fn error_payload(error: JsonRpcError) -> ErrorPayload {
    ErrorPayload {
        code: error.code,
        message: error.message.into(),
        // A JSON value always has a text.
        data: error.data.and_then(|data| serde_json::value::to_raw_value(&data).ok()),
    }
}

/// Decodes the body of a 2xx answer. A JSON-RPC error object, an undecodable body and a framing that does not
/// match the request (a batch for a single request or the other way round) are node failures; for a batch, an
/// error in any element fails the node as a whole (CRD ch.35 D35.8 (ii)).
fn decode_answer(bytes: &[u8], is_batch: bool) -> Result<ResponsePacket, NodeFailure> {
    let packet = serde_json::from_slice::<ResponsePacket>(bytes)
        .map_err(|_| NodeFailure::Transport("undecodable JSON-RPC response body".to_owned()))?;
    let json_rpc = |payload: &ErrorPayload| NodeFailure::JsonRpc {
        payload: payload.clone(),
        http_status: None,
    };
    match (&packet, is_batch) {
        (ResponsePacket::Single(response), false) => match &response.payload {
            ResponsePayload::Failure(payload) => Err(json_rpc(payload)),
            ResponsePayload::Success(_) => Ok(packet),
        },
        (ResponsePacket::Batch(responses), true) => {
            let failed = responses.iter().find_map(|response| match &response.payload {
                ResponsePayload::Failure(payload) => Some(json_rpc(payload)),
                ResponsePayload::Success(_) => None,
            });
            match failed {
                Some(failure) => Err(failure),
                None => Ok(packet),
            }
        },
        (ResponsePacket::Batch(_), false) => Err(NodeFailure::Transport(
            "a batch response answered a single request".to_owned(),
        )),
        (ResponsePacket::Single(_), true) => Err(NodeFailure::Transport(
            "a single response answered a batch request".to_owned(),
        )),
    }
}

/// The share of its time without an answer after which a dropped exchange counts as silent for all of it. A caller that
/// bounds its request by a timer of the same length starts that timer a moment before the exchange begins, so its timer
/// ends first and the exchange is dropped just before its own end.
const SILENT_SHARE: f64 = 0.9;

/// The report of one exchange to the record of its node (item (b)). It is made once; an answer that comes after the
/// report of the silence is an answer (R64.4 item 6). An exchange that its caller ends before its time without an
/// answer has passed reports nothing. An exchange with a node that is in no set reports nothing at all.
pub(super) struct ExchangeReport<'a> {
    place: Option<&'a NodePlace>,
    method: &'a str,
    began: f64,
    /// After how many seconds without an answer the node is silent.
    pub(super) silent_after_s: f64,
    /// Nothing has been reported yet.
    open: bool,
    /// Of the failures only a `slow_down` is one of the node.
    only_slow_down: bool,
}

impl<'a> ExchangeReport<'a> {
    /// The exchange begins now.
    pub(super) fn begin(place: Option<&'a NodePlace>, method: &'a str, silent_after_s: f64) -> ExchangeReport<'a> {
        ExchangeReport {
            place,
            method,
            began: now_float(),
            silent_after_s,
            open: true,
            only_slow_down: false,
        }
    }

    /// This exchange asks for the nonce kind of the node alone: how it ends is no failure of the node, but for
    /// `slow_down` (item (c)). A node that serves everything else would else go on hold for it after every check.
    pub(super) fn of_kind_question(mut self) -> Self {
        self.only_slow_down = true;
        self
    }

    fn failed(&self, failure: HealthFailure) {
        if self.only_slow_down && failure.reason != FailureReason::SlowDown {
            return;
        }
        if let Some(place) = self.place {
            place.failed(self.began, failure.to_request(self.method));
        }
    }

    /// The time without an answer has passed.
    pub(super) fn silent(&mut self) {
        if std::mem::replace(&mut self.open, false) {
            self.failed(HealthFailure::new(FailureReason::Timeout));
        }
    }

    /// The node answered.
    pub(super) fn answered(&mut self, verdict: &Verdict) {
        self.open = false;
        match (verdict, self.place) {
            (Verdict::Result, Some(place)) => place.served(self.method),
            (Verdict::AboutRequest, Some(place)) => place.responded(),
            // After the report of the silence this belongs to the same failure, as the record knows by the beginning of
            // the exchange; it can still make the hold of a `slow_down` longer (R64.4 item 2).
            (Verdict::Failure(failure), _) => self.failed(failure.clone()),
            (_, None) => (),
        }
    }

    /// The connection failed. After the report of the silence that is no second failure.
    pub(super) fn broken(&mut self) {
        if std::mem::replace(&mut self.open, false) {
            self.failed(HealthFailure::new(FailureReason::Unreachable));
        }
    }
}

impl Drop for ExchangeReport<'_> {
    fn drop(&mut self) {
        if self.open && now_float() - self.began >= self.silent_after_s * SILENT_SHARE {
            self.silent();
        }
    }
}
