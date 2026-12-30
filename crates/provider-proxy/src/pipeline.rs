//! The chain of steps every model call passes through (docs/proxy-sidecar.md §7.1).
//!
//! A fresh set of steps is created for each call. This means a step can maintain a
//! per-call state internally. State that spans the session (like the trace file,
//! totals, budgets, etc) lives behind an `Arc` that the step holds.
//!
//! For one call the order of events is 
//! 1. `before_forward` on each step in order. The first `Deny` that we encounter 
//!     stops the call. 
//! 2. `on_chunk` which is called on each step for every chunk of the providers
//!     response.
//! 3. `on_complete` which is called on each step in order. This is called exactly
//!     once irrespective of what happened.
//!
//! The final step is the recorder so that all events are visible and can be recorded.

use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny { rule: String, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Sent to the provider and its whole response passed back.
    Forwarded,
    /// Refused by a step before forwarding.
    Denied,
    /// The provider couldn't be reached, or its response broke off.
    UpstreamError,
    /// The request body was unreadable, too large or not a JSON object.
    BadRequest,
    /// A method or path the proxy doesn't serve.
    NotFound,
    /// The client went away before the response was complete.
    ClientDisconnected,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RequestSummary {
    pub method: String,
    pub path: String,
    pub bytes: u64,
    pub sha256: Option<String>,
    pub model: Option<String>,
    pub stream: Option<bool>,
    pub max_tokens: Option<u64>,
    pub message_count: Option<usize>,
    pub tool_count: Option<usize>,
}

impl RequestSummary {
    /// Fill in the fields a policy would look at, from a parsed request body.
    pub fn read_body(&mut self, body: &Value) {
        self.model = body.get("model").and_then(Value::as_str).map(str::to_owned);
        self.stream = body.get("stream").and_then(Value::as_bool);
        self.max_tokens = body
            .get("max_tokens")
            .or_else(|| body.get("max_completion_tokens"))
            .and_then(Value::as_u64);
        self.message_count = body.get("messages").and_then(Value::as_array).map(Vec::len);
        self.tool_count = body.get("tools").and_then(Value::as_array).map(Vec::len);
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ResponseSummary {
    pub status: Option<u16>,
    pub bytes: u64,
    pub finish_reason: Option<String>,
    pub error: Option<String>,
    #[serde(skip)]
    pub content_type: Option<String>,
}

/// Token usage converted to common names and the provider's object as received.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub raw: Value,
}

/// Everything known about one model call. Steps read and fill this in.
#[derive(Debug)]
pub struct Call {
    pub seq: u64,
    pub call_id: Option<String>,
    pub ts_start: DateTime<Utc>,
    pub started: Instant,
    pub first_byte: Option<Instant>,
    pub request: RequestSummary,
    pub response: ResponseSummary,
    pub usage: Option<Usage>,
    pub decision: Decision,
    /// What steps changed in the request, e.g. "max_tokens 32000→8000".
    /// If this is non-empty the request is re-serialized before forwarding.
    pub changes: Vec<String>,
    pub outcome: Outcome,
}

impl Call {
    pub fn new(seq: u64, call_id: Option<String>, method: &str, path: &str) -> Call {
        Call {
            seq,
            call_id,
            ts_start: Utc::now(),
            started: Instant::now(),
            first_byte: None,
            request: RequestSummary {
                method: method.to_owned(),
                path: path.to_owned(),
                ..Default::default()
            },
            response: ResponseSummary::default(),
            usage: None,
            decision: Decision::Allow,
            changes: Vec::new(),
            outcome: Outcome::Forwarded,
        }
    }
}

pub trait Step: Send {
    /// Runs before forwarding. Can refuse the call or change the request
    /// body (recording what it changed in `call.changes`).
    fn before_forward(&mut self, _call: &mut Call, _body: &mut Value) -> Decision {
        Decision::Allow
    }
    /// Sees each chunk of the provider's response as it streams through.
    fn on_chunk(&mut self, _call: &mut Call, _chunk: &[u8]) {}
    /// Runs once per call, whatever happened.
    fn on_complete(&mut self, _call: &mut Call) {}
}

/// The steps for one call.
pub struct Steps(Vec<Box<dyn Step>>);

impl Steps {
    pub fn new(steps: Vec<Box<dyn Step>>) -> Steps {
        Steps(steps)
    }

    /// Run `before_forward` in order. On the first refusal we record it in the
    /// call and stop. Later steps don't see the request.
    pub fn before_forward(&mut self, call: &mut Call, body: &mut Value) -> Decision {
        for step in &mut self.0 {
            let decision = step.before_forward(call, body);
            if let Decision::Deny { .. } = decision {
                call.decision = decision.clone();
                call.outcome = Outcome::Denied;
                return decision;
            }
        }
        Decision::Allow
    }

    pub fn on_chunk(&mut self, call: &mut Call, chunk: &[u8]) {
        for step in &mut self.0 {
            step.on_chunk(call, chunk);
        }
    }

    pub fn on_complete(&mut self, call: &mut Call) {
        for step in &mut self.0 {
            step.on_complete(call);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Refuse;
    impl Step for Refuse {
        fn before_forward(&mut self, _: &mut Call, _: &mut Value) -> Decision {
            Decision::Deny { rule: "test.refuse".into(), reason: "no".into() }
        }
    }

    struct Seen(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);
    impl Step for Seen {
        fn before_forward(&mut self, _: &mut Call, _: &mut Value) -> Decision {
            self.0.lock().unwrap().push("before");
            Decision::Allow
        }
        fn on_complete(&mut self, _: &mut Call) {
            self.0.lock().unwrap().push("complete");
        }
    }

    #[test]
    fn first_refusal_stops_later_steps_but_completion_still_runs() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut steps = Steps::new(vec![Box::new(Refuse), Box::new(Seen(log.clone()))]);
        let mut call = Call::new(1, None, "POST", "/chat/completions");
        let decision = steps.before_forward(&mut call, &mut json!({}));
        assert!(matches!(decision, Decision::Deny { .. }));
        assert_eq!(call.outcome, Outcome::Denied);
        steps.on_complete(&mut call);
        assert_eq!(*log.lock().unwrap(), vec!["complete"]);
    }

    #[test]
    fn request_summary_reads_policy_fields() {
        let mut s = RequestSummary::default();
        s.read_body(&json!({"model": "m", "stream": true, "max_completion_tokens": 50,
                            "messages": [1, 2, 3], "tools": [1]}));
        assert_eq!(s.model.as_deref(), Some("m"));
        assert_eq!(s.stream, Some(true));
        assert_eq!(s.max_tokens, Some(50));
        assert_eq!(s.message_count, Some(3));
        assert_eq!(s.tool_count, Some(1));
    }
}
