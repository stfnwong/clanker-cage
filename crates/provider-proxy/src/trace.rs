//! The proxy's trace log (docs/proxy-sidecar.md §8) and the recorder step
//! that writes one `llm_call` record per call.
//!
//! Each record is written and flushed as a single line, under one lock that
//! also guards the running session totals. Each record's totals therefore
//! match the order of the lines in the file.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::Config;
use crate::pipeline::{Call, Decision, Outcome, Step};

pub const SCHEMA: &str = "clanker.proxy.trace/1";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Totals {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub denied: u64,
    pub upstream_errors: u64,
}

struct Inner {
    file: File,
    totals: Totals,
}

pub struct TraceLog {
    session_id: String,
    inner: Mutex<Inner>,
}

pub fn timestamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl TraceLog {
    /// Open the trace for appending. A resumed session starts a new proxy
    /// on the same file, and each run begins with its own `proxy_start`.
    pub fn open(path: &Path, session_id: &str) -> Result<TraceLog> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("cannot open trace file {}", path.display()))?;
        Ok(TraceLog {
            session_id: session_id.to_owned(),
            inner: Mutex::new(Inner { file, totals: Totals::default() }),
        })
    }

    pub fn totals(&self) -> Totals {
        self.inner.lock().expect("trace lock").totals
    }

    fn write_line(inner: &mut Inner, record: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        inner.file.write_all(&line)?;
        inner.file.flush()?;
        Ok(())
    }

    pub fn write_start(&self, cfg: &Config, listen: std::net::SocketAddr) -> Result<()> {
        let record = json!({
            "schema": SCHEMA,
            "kind": "proxy_start",
            "ts": timestamp(Utc::now()),
            "session_id": self.session_id,
            "proxy_version": env!("CARGO_PKG_VERSION"),
            "listen": listen.to_string(),
            "upstream": {"provider": cfg.upstream.provider, "base_url": cfg.upstream.base_url},
            "policy": Value::Null,
        });
        TraceLog::write_line(&mut self.inner.lock().expect("trace lock"), &record)
    }

    pub fn write_end(&self, reason: &str) -> Result<()> {
        let mut inner = self.inner.lock().expect("trace lock");
        let record = json!({
            "schema": SCHEMA,
            "kind": "proxy_end",
            "ts": timestamp(Utc::now()),
            "session_id": self.session_id,
            "reason": reason,
            "session_totals": inner.totals,
        });
        TraceLog::write_line(&mut inner, &record)
    }

    /// Add one call to the totals and write its `llm_call` record.
    pub fn record_call(&self, call: &Call) -> Result<()> {
        let mut inner = self.inner.lock().expect("trace lock");
        let t = &mut inner.totals;
        t.calls += 1;
        if let Some(u) = &call.usage {
            t.input_tokens += u.input_tokens.unwrap_or(0);
            t.output_tokens += u.output_tokens.unwrap_or(0);
        }
        match call.outcome {
            Outcome::Denied => t.denied += 1,
            Outcome::UpstreamError => t.upstream_errors += 1,
            _ => {}
        }
        let totals = *t;

        let ts_end = Utc::now();
        let ms = |d: std::time::Duration| d.as_millis() as u64;
        let (action, rule, reason) = match &call.decision {
            Decision::Allow => ("allow", None, None),
            Decision::Deny { rule, reason } => ("deny", Some(rule.as_str()), Some(reason.as_str())),
        };
        let record = json!({
            "schema": SCHEMA,
            "kind": "llm_call",
            "session_id": self.session_id,
            "seq": call.seq,
            "call_id": call.call_id,
            "ts_start": timestamp(call.ts_start),
            "ts_end": timestamp(ts_end),
            "duration_ms": ms(call.started.elapsed()),
            "ttfb_ms": call.first_byte.map(|t| ms(t - call.started)),
            "outcome": call.outcome,
            "request": call.request,
            "response": call.response,
            "usage": call.usage,
            "decision": {"action": action, "rule": rule, "reason": reason},
            "changes": call.changes,
            "session_totals": totals,
        });
        TraceLog::write_line(&mut inner, &record)
    }
}

/// The recorder step. This step always comes last so that it has visibility of all 
/// previous steps.
pub struct Recorder(pub Arc<TraceLog>);

impl Step for Recorder {
    fn on_complete(&mut self, call: &mut Call) {
        if let Err(e) = self.0.record_call(call) {
            // A broken trace shouldn't take down the session
            eprintln!("clanker-proxy: failed to write trace record for call {}: {e:#}", call.seq);
        }
    }
}
