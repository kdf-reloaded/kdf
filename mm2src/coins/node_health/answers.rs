//! The shared mapping of HTTP and JSON-RPC answers to failures of a node (CRD ch.64 R64.3).
//!
//! `None` from a classifier means "no failure of the node": the answer is about the request, and the request may go to
//! the next node. Nothing here logs, and no answer of these functions carries a text of the node.

use super::{FailureReason, NodeFailure};
use serde_json::Value as Json;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

/// The most bytes of the body of a failure answer that are read (R64.3 item 2). [`classify_http`] looks at no more, and
/// a transport needs to keep no more.
pub const FAILURE_BODY_BOUND: usize = 64 * 1024;

/// What the node was answering (R64.3 items 3 and 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswerTo {
    /// An ordinary request.
    Request,
    /// The family's check, which failed with this answer as a whole: there is always a failure, unless the answer
    /// carries a result after all.
    Check,
}

/// "too many requests", "rate limit", and requests per unit of time ("requests per second", "req/s"), without regard to
/// case (R64.3 item 4).
static RATE_PHRASE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?i)\btoo many requests\b",
        r"|\brate[ -]?limit",
        r"|\b(?:requests?|reqs?)\s*(?:per|/)\s*(?:\d+\s*)?(?:s|secs?|seconds?|m|mins?|minutes?|h|hours?|days?|months?)\b",
    ))
    .expect("the rate phrase pattern is valid")
});

/// The failure of a node that gave an HTTP answer with `status`, or `None`. It judges an answer that is not a success;
/// for a 2xx status it is always `None`, and the family reads the body ([`classify_json_rpc`], [`undecodable_answer`]).
///
/// `retry_after` is the raw value of the `Retry-After` header (seconds or a date) and `now` the time of the answer. The
/// body is read only for a 4xx status that R64.3 does not name and for 500, and only without a `Retry-After`: a JSON-RPC
/// answer in the first and a JSON-RPC error in the second decides (R64.3 item 2).
pub fn classify_http(
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
    now: f64,
    to: AnswerTo,
) -> Option<NodeFailure> {
    if (200..300).contains(&status) {
        return None;
    }
    if status == 429 || (status >= 400 && retry_after.is_some()) {
        return Some(NodeFailure::slow_down(
            retry_after.and_then(|value| named_secs(value, now)),
        ));
    }
    if let Some(errors) = deciding_errors(status, retry_after, body) {
        return failure_of_errors(&errors, to);
    }
    match status {
        408 | 500.. => Some(NodeFailure::new(FailureReason::ServerError)),
        401 | 403 => Some(NodeFailure::new(FailureReason::Refused)),
        404 => Some(NodeFailure::new(FailureReason::NotFound)),
        400..=499 if to == AnswerTo::Check => Some(NodeFailure::new(FailureReason::WrongKind)),
        400..=499 => None,
        // A redirect or an informational status is no answer the client can read.
        _ => Some(undecodable_answer(to)),
    }
}

/// The JSON-RPC errors by which an HTTP answer with a failure status is judged in place of its status (R64.3 item 2):
/// those in the body of a 4xx that R64.3 does not name, none when every answer in it is a result, and those in the body
/// of a 500, at least one. `None` when the status decides, as it does whenever there is a `Retry-After`.
fn deciding_errors(status: u16, retry_after: Option<&str>, body: &[u8]) -> Option<Vec<JsonRpcError>> {
    let reads_body = match status {
        401 | 403 | 404 | 408 | 429 => false,
        400..=500 => retry_after.is_none(),
        _ => false,
    };
    if !reads_body {
        return None;
    }
    json_rpc_errors(body).filter(|errors| status != 500 || !errors.is_empty())
}

/// The JSON-RPC error that is the answer of a node which sent it with a failure status, or `None` when the status is
/// the answer. The conditions are those of [`classify_http`], so a caller that hands the error on and the record
/// never judge one answer in two ways. The first error of a batch.
pub fn json_rpc_error_of_http(status: u16, retry_after: Option<&str>, body: &[u8]) -> Option<JsonRpcError> {
    deciding_errors(status, retry_after, body)?.into_iter().next()
}

/// An error object of a JSON-RPC answer.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonRpcError {
    pub code: i64,
    /// The message of the node; empty when the object has none.
    pub message: String,
    pub data: Option<Json>,
}

/// The failure that the errors of one JSON-RPC answer stand for together, or `None`: `slow_down` when one of them does.
fn failure_of_errors(errors: &[JsonRpcError], to: AnswerTo) -> Option<NodeFailure> {
    let mut failures: Vec<NodeFailure> = errors
        .iter()
        .filter_map(|error| classify_json_rpc(error.code, &error.message, to))
        .collect();
    let slow_down = failures.iter().position(|f| f.reason == FailureReason::SlowDown);
    (!failures.is_empty()).then(|| failures.swap_remove(slow_down.unwrap_or(0)))
}

/// The failure of a node that answered with a JSON-RPC error, or `None`: `slow_down` for the code 429 and for a clear
/// rate phrase, whatever the code; else nothing on an ordinary request and `wrong_kind` when the check failed with it.
/// An error that a family reads as a failure by a code of its own protocol, such as "busy", is judged there first.
pub fn classify_json_rpc(code: i64, message: &str, to: AnswerTo) -> Option<NodeFailure> {
    if code == 429 || RATE_PHRASE.is_match(message) {
        return Some(NodeFailure::slow_down(None));
    }
    match to {
        AnswerTo::Request => None,
        AnswerTo::Check => Some(NodeFailure::new(FailureReason::WrongKind)),
    }
}

/// The failure of a node whose answer cannot be decoded (R64.3 item 3).
pub fn undecodable_answer(to: AnswerTo) -> NodeFailure {
    NodeFailure::new(match to {
        AnswerTo::Request => FailureReason::ServerError,
        AnswerTo::Check => FailureReason::WrongKind,
    })
}

/// The seconds from `now` that a `Retry-After` value names (RFC 9110 section 10.2.3), 0 for a date in the past. `None`
/// for a value that cannot be read.
fn named_secs(value: &str, now: f64) -> Option<f64> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // As a float, so that a number of any length is read.
        return value.parse().ok();
    }
    let date = httpdate::parse_http_date(value).ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((date.as_secs_f64() - now).max(0.))
}

/// The errors in `body` when it is a JSON-RPC answer, single or batch; empty when every answer in it
/// is a result. `None` when it is none.
fn json_rpc_errors(body: &[u8]) -> Option<Vec<JsonRpcError>> {
    let body: Json = serde_json::from_slice(&body[..body.len().min(FAILURE_BODY_BOUND)]).ok()?;
    let answers = match &body {
        Json::Array(answers) if !answers.is_empty() => answers.as_slice(),
        single => std::slice::from_ref(single),
    };
    let mut errors = Vec::new();
    for answer in answers {
        let error = &answer["error"];
        if let Some(code) = error["code"].as_i64() {
            errors.push(JsonRpcError {
                code,
                message: error["message"].as_str().unwrap_or("").to_owned(),
                data: error.get("data").filter(|data| !data.is_null()).cloned(),
            });
        } else if answer.get("result").is_none() {
            return None;
        }
    }
    Some(errors)
}
