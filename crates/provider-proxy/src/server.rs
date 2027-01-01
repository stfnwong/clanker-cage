//! The proxy server (docs/proxy-sidecar.md §5.3, §7).
//!
//! Serves `POST /chat/completions` (forwarded to the provider with the API key
//! added) and `GET /health`. Every other request gets 404. Every request except
//! `/health` passes through the steps and is recorded.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::{Stream, TryStreamExt};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use hyper_util::server::graceful::GracefulShutdown;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::{self, Auth, Config};
use crate::pipeline::{Call, Decision, Outcome, Step, Steps};
use crate::trace::{Recorder, TraceLog};
use crate::usage::UsageStep;

/// Requests larger than this are refused with 413.
pub const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
/// After a shutdown signal, how long in-flight calls get to finish.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
pub const CALL_ID_HEADER: &str = "x-clanker-call-id";

type BoxError = Box<dyn std::error::Error + Send + Sync>;
/// Response body: either a whole buffer or the provider's stream passed through.
/// Not `Sync` because the stream holds the call's steps.
type Body = UnsyncBoxBody<Bytes, BoxError>;

fn full(data: impl Into<Bytes>) -> Body {
    Full::new(data.into()).map_err(|never| match never {}).boxed_unsync()
}

struct Proxy {
    cfg: Config,
    key: String,
    client: reqwest::Client,
    trace: Arc<TraceLog>,
    seq: AtomicU64,
}

impl Proxy {
    fn steps(&self) -> Steps {
        let steps: Vec<Box<dyn Step>> = vec![
            Box::new(UsageStep::new()),
            // (future) policy steps go here, before the recorder.
            Box::new(Recorder(self.trace.clone())),
        ];
        Steps::new(steps)
    }
}

/// Run the proxy until `shutdown` resolves (with some reason such as "sigterm").
/// Then give in-flight calls a few seconds and write `proxy_end`.
pub async fn run<F>(cfg: Config, shutdown: F) -> Result<()>
where
    F: Future<Output = &'static str> + Send + 'static,
{
    let key = config::read_key(&cfg.upstream.key_file)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.upstream.timeout_s))
        .build()
        .context("cannot build HTTP client")?;
    let trace = Arc::new(TraceLog::open(&cfg.trace.path, &cfg.session_id)?);

    // A ready file from an earlier run would make the CLI think we're up.
    let _ = std::fs::remove_file(&cfg.trace.ready_file);

    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("cannot listen on {}", cfg.listen))?;
    let addr: SocketAddr = listener.local_addr()?;

    trace.write_start(&cfg, addr)?;
    let ready_file = cfg.trace.ready_file.clone();
    let proxy = Arc::new(Proxy { cfg, key, client, trace: trace.clone(), seq: AtomicU64::new(0) });

    std::fs::write(&ready_file, format!("{addr}\n"))
        .with_context(|| format!("cannot write ready file {}", ready_file.display()))?;
    eprintln!("clanker-proxy: listening on {addr}");

    // hyper 1 has no server loop of its own. accept connections here and hand
    // each to hyper. `graceful` tracks them so shutdown can wait for them.
    let http = hyper::server::conn::http1::Builder::new();
    let graceful = GracefulShutdown::new();
    let mut shutdown = pin!(shutdown);
    let reason = loop {
        tokio::select! {
            reason = &mut shutdown => break reason,
            accepted = listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        // For example, out of file descriptors. Don't spin.
                        eprintln!("clanker-proxy: accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let proxy = proxy.clone();
                let service = service_fn(move |req| {
                    let proxy = proxy.clone();
                    async move { Ok::<_, Infallible>(handle(proxy, req).await) }
                });
                let conn = graceful.watch(http.serve_connection(TokioIo::new(stream), service));
                tokio::spawn(async move {
                    if let Err(e) = conn.await {
                        eprintln!("clanker-proxy: connection error: {e}");
                    }
                });
            }
        }
    };

    // Stop accepting - let idle connections close and in-flight calls finish.
    drop(listener);
    if tokio::time::timeout(SHUTDOWN_GRACE, graceful.shutdown()).await.is_err() {
        eprintln!("clanker-proxy: calls still running after {SHUTDOWN_GRACE:?}; stopping anyway");
    }
    let _ = std::fs::remove_file(&ready_file);
    trace.write_end(reason)
}

fn error_response(status: StatusCode, kind: &str, message: &str, code: Option<&str>) -> Response<Body> {
    let body = json!({"error": {"type": kind, "code": code, "message": message}});
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(full(body.to_string()))
        .expect("valid response")
}

async fn read_body(body: &mut Incoming) -> std::result::Result<Vec<u8>, (StatusCode, String)> {
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| (StatusCode::BAD_REQUEST, format!("cannot read request body: {e}")))?;
        // Trailers, if any, are ignored.
        let Ok(chunk) = frame.into_data() else { continue };
        if buf.len() + chunk.len() > MAX_REQUEST_BYTES {
            return Err((StatusCode::PAYLOAD_TOO_LARGE,
                        format!("request body larger than {MAX_REQUEST_BYTES} bytes")));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Complete a call that ends before reaching the provider and return its response.
fn finish_early(steps: &mut Steps, call: &mut Call, outcome: Outcome, status: StatusCode,
                response: Response<Body>) -> Response<Body> {
    call.outcome = outcome;
    call.response.status = Some(status.as_u16());
    steps.on_complete(call);
    response
}

async fn handle(proxy: Arc<Proxy>, req: Request<Incoming>) -> Response<Body> {
    let (method, path) = (req.method().clone(), req.uri().path().to_owned());
    if method == Method::GET && path == "/health" {
        return Response::new(full("ok"));
    }

    let seq = proxy.seq.fetch_add(1, Ordering::SeqCst) + 1;
    let call_id = req
        .headers()
        .get(CALL_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut call = Call::new(seq, call_id, method.as_str(), &path);
    let mut steps = proxy.steps();

    if !(method == Method::POST && path == "/chat/completions") {
        let msg = format!("{method} {path} is not served by the clanker proxy");
        let resp = error_response(StatusCode::NOT_FOUND, "not_found", &msg, None);
        return finish_early(&mut steps, &mut call, Outcome::NotFound, StatusCode::NOT_FOUND, resp);
    }

    let mut body = req.into_body();
    let raw = match read_body(&mut body).await {
        Ok(raw) => raw,
        Err((status, msg)) => {
            call.response.error = Some(msg.clone());
            let resp = error_response(status, "bad_request", &msg, None);
            return finish_early(&mut steps, &mut call, Outcome::BadRequest, status, resp);
        }
    };
    call.request.bytes = raw.len() as u64;
    call.request.sha256 = Some(hex::encode(Sha256::digest(&raw)));

    let mut json_body: Value = match serde_json::from_slice::<Value>(&raw) {
        Ok(v) if v.is_object() => v,
        _ => {
            let msg = "request body is not a JSON object";
            call.response.error = Some(msg.into());
            let resp = error_response(StatusCode::BAD_REQUEST, "bad_request", msg, None);
            return finish_early(&mut steps, &mut call, Outcome::BadRequest, StatusCode::BAD_REQUEST, resp);
        }
    };
    call.request.read_body(&json_body);

    if let Decision::Deny { rule, reason } = steps.before_forward(&mut call, &mut json_body) {
        call.response.status = Some(StatusCode::FORBIDDEN.as_u16());
        steps.on_complete(&mut call);
        return error_response(StatusCode::FORBIDDEN, "policy_denied", &reason, Some(&rule));
    }

    // Forward the exact bytes received unless a step changed the request.
    let forward_body = if call.changes.is_empty() {
        raw
    } else {
        serde_json::to_vec(&json_body).expect("serializable")
    };

    let mut upstream = proxy.client.post(proxy.cfg.chat_completions_url());
    upstream = match proxy.cfg.upstream.auth {
        Auth::Bearer => upstream.header(AUTHORIZATION, format!("Bearer {}", proxy.key)),
    };
    let upstream = upstream
        .header(CONTENT_TYPE, "application/json")
        .body(forward_body)
        .send()
        .await;

    let upstream = match upstream {
        Ok(r) => r,
        Err(e) => {
            // reqwest errors include the URL but never our headers, so the key can't leak here.
            let msg = format!("cannot reach provider: {e}");
            call.response.error = Some(msg.clone());
            let resp = error_response(StatusCode::BAD_GATEWAY, "upstream_error", &msg, None);
            return finish_early(&mut steps, &mut call, Outcome::UpstreamError, StatusCode::BAD_GATEWAY, resp);
        }
    };

    let status = upstream.status();
    let content_type = upstream.headers().get(CONTENT_TYPE).cloned();
    call.response.status = Some(status.as_u16());
    call.response.content_type = content_type.as_ref().and_then(|v| v.to_str().ok()).map(str::to_owned);

    let stream = CallStream {
        inner: Box::pin(upstream.bytes_stream()),
        call: Some(call),
        steps,
    };
    let mut builder = Response::builder().status(status.as_u16());
    if let Some(ct) = content_type {
        builder = builder.header(CONTENT_TYPE, ct);
    } else {
        builder = builder.header(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    }
    let body = StreamBody::new(stream.map_ok(Frame::data).map_err(BoxError::from));
    builder.body(body.boxed_unsync()).expect("valid response")
}

type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// Pass the provider's response through to the client showing each chunk to the steps.
/// This completes the call exactly once, either at the end of the response, on an error
/// or when the client drops.
struct CallStream {
    inner: ByteStream,
    call: Option<Call>,
    steps: Steps,
}

impl CallStream {
    fn complete(&mut self, outcome: Outcome, error: Option<String>) {
        if let Some(mut call) = self.call.take() {
            call.outcome = outcome;
            if error.is_some() {
                call.response.error = error;
            }
            self.steps.on_complete(&mut call);
        }
    }
}

impl Stream for CallStream {
    type Item = reqwest::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Some(call) = this.call.as_mut() {
                    call.first_byte.get_or_insert_with(Instant::now);
                    call.response.bytes += chunk.len() as u64;
                    this.steps.on_chunk(call, &chunk);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(e))) => {
                this.complete(Outcome::UpstreamError, Some(format!("provider response broke off: {e}")));
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                this.complete(Outcome::Forwarded, None);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for CallStream {
    fn drop(&mut self) {
        self.complete(Outcome::ClientDisconnected, None);
    }
}
