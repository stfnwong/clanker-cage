//! The usage step: finds token usage and the finish reason in the provider's
//! response (docs/proxy-sidecar.md §7.3). This is the proxy's only
//! provider-specific code.
//!
//! Streamed responses (`text/event-stream`) are read line by line as they pass
//! through. Usage normally arrives in the last `data:` chunk. Other responses
//! are buffered (up to a cap) and parsed as one JSON body at the end.

use serde_json::Value;

use crate::pipeline::{Call, Step, Usage};

/// Non-streamed bodies larger than this aren't parsed for usage.
const MAX_BUFFERED_BODY: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub struct UsageStep {
    line: Vec<u8>,
    body: Vec<u8>,
    body_too_large: bool,
}

impl UsageStep {
    pub fn new() -> UsageStep {
        UsageStep::default()
    }

    fn read_event(call: &mut Call, data: &[u8]) {
        let data = trim(data);
        if data.is_empty() || data == b"[DONE]" {
            return;
        }
        if let Ok(event) = serde_json::from_slice::<Value>(data) {
            read_message(call, &event);
        }
    }

    fn read_line(call: &mut Call, line: &[u8]) {
        if let Some(data) = line.strip_prefix(b"data:") {
            UsageStep::read_event(call, data);
        }
    }
}

impl Step for UsageStep {
    fn on_chunk(&mut self, call: &mut Call, chunk: &[u8]) {
        if is_event_stream(call) {
            for &byte in chunk {
                if byte == b'\n' {
                    let line = std::mem::take(&mut self.line);
                    UsageStep::read_line(call, &line);
                } else {
                    self.line.push(byte);
                }
            }
        } else if !self.body_too_large {
            if self.body.len() + chunk.len() > MAX_BUFFERED_BODY {
                self.body_too_large = true;
                self.body = Vec::new();
            } else {
                self.body.extend_from_slice(chunk);
            }
        }
    }

    fn on_complete(&mut self, call: &mut Call) {
        if is_event_stream(call) {
            let line = std::mem::take(&mut self.line);
            UsageStep::read_line(call, &line);
        } else if !self.body.is_empty() {
            if let Ok(body) = serde_json::from_slice::<Value>(&self.body) {
                read_message(call, &body);
            }
        }
    }
}

fn is_event_stream(call: &Call) -> bool {
    call.response
        .content_type
        .as_deref()
        .is_some_and(|ct| ct.starts_with("text/event-stream"))
}

/// Read usage and finish reason from one streamed event or a whole response.
fn read_message(call: &mut Call, message: &Value) {
    if let Some(usage) = message.get("usage").filter(|u| u.is_object()) {
        call.usage = Some(normalize(usage));
    }

    let finish = message
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str);

    if let Some(reason) = finish {
        call.response.finish_reason = Some(reason.to_owned());
    }
}

/// Convert a provider's usage object to the common names. Knows the
/// OpenAI/DeepSeek names and, for later, Anthropic's.
pub fn normalize(raw: &Value) -> Usage {
    let num = |path: &[&str]| -> Option<u64> {
        let mut v = raw;
        for key in path {
            v = v.get(*key)?;
        }
        v.as_u64()
    };

    let first = |paths: &[&[&str]]| paths.iter().find_map(|p| num(p));
    Usage {
        input_tokens: first(&[&["prompt_tokens"], &["input_tokens"]]),
        output_tokens: first(&[&["completion_tokens"], &["output_tokens"]]),
        cache_read_tokens: first(&[
            &["prompt_cache_hit_tokens"],              // DeepSeek
            &["prompt_tokens_details", "cached_tokens"], // OpenAI (DeepSeek sends it too)
            &["cache_read_input_tokens"],              // Anthropic
        ]),
        reasoning_tokens: first(&[&["completion_tokens_details", "reasoning_tokens"]]),
        raw: raw.clone(),
    }
}

fn trim(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s {
        if first.is_ascii_whitespace() { s = rest } else { break }
    }
    while let [rest @ .., last] = s {
        if last.is_ascii_whitespace() { s = rest } else { break }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(content_type: &str) -> Call {
        let mut c = Call::new(1, None, "POST", "/chat/completions");
        c.response.content_type = Some(content_type.into());
        c
    }

    // A real DeepSeek usage object, from a recorded session.
    fn deepseek_usage() -> Value {
        json!({"prompt_tokens": 569, "completion_tokens": 37, "total_tokens": 606,
               "prompt_tokens_details": {"cached_tokens": 512},
               "prompt_cache_hit_tokens": 512, "prompt_cache_miss_tokens": 57})
    }

    #[test]
    fn normalizes_deepseek_usage_and_keeps_raw() {
        let u = normalize(&deepseek_usage());
        assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens), (Some(569), Some(37), Some(512)));
        assert_eq!(u.reasoning_tokens, None);
        assert_eq!(u.raw, deepseek_usage());
    }

    #[test]
    fn stream_split_at_awkward_points() {
        let stream = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": deepseek_usage()}),
        );
        let mut c = call("text/event-stream; charset=utf-8");
        let mut step = UsageStep::new();
        for piece in stream.as_bytes().chunks(7) {
            step.on_chunk(&mut c, piece);
        }
        step.on_complete(&mut c);
        assert_eq!(c.usage.unwrap().input_tokens, Some(569));
        assert_eq!(c.response.finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn last_line_without_newline_is_still_read() {
        let mut c = call("text/event-stream");
        let mut step = UsageStep::new();
        step.on_chunk(&mut c, format!("data: {}", json!({"usage": {"prompt_tokens": 3}})).as_bytes());
        step.on_complete(&mut c);
        assert_eq!(c.usage.unwrap().input_tokens, Some(3));
    }

    #[test]
    fn non_streamed_json_body() {
        let body = json!({"choices": [{"message": {"content": "x"}, "finish_reason": "tool_calls"}],
                          "usage": {"prompt_tokens": 10, "completion_tokens": 2}});
        let mut c = call("application/json");
        let mut step = UsageStep::new();
        let bytes = body.to_string();
        let (a, b) = bytes.as_bytes().split_at(5);
        step.on_chunk(&mut c, a);
        step.on_chunk(&mut c, b);
        step.on_complete(&mut c);
        assert_eq!(c.usage.unwrap().output_tokens, Some(2));
        assert_eq!(c.response.finish_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn no_usage_reported_leaves_none() {
        let mut c = call("application/json");
        let mut step = UsageStep::new();
        step.on_chunk(&mut c, br#"{"error": {"message": "bad key"}}"#);
        step.on_complete(&mut c);
        assert!(c.usage.is_none());
    }
}
