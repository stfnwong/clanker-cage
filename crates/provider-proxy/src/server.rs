//! The proxy server (docs/proxy-sidecar.md §5.3, §7).
//!
//! Serves `POST /chat/completions` (forwarded to the provider with the API key
//! added) and `GET /health`. Every other request gets 404. Every request except
//! `/health` passes through the steps and is recorded.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::Stream;
use hyper::body::HttpBody;
use hyper::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Method, Request, Response, Server, StatusCode};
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

/// Run the proxy until `shutdown` resolves (with a reason such as "sigterm").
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

    let listener = std::net::TcpListener::bind(cfg.listen)
        .with_context(|| format!("cannot listen on {}", cfg.listen))?;
    listener.set_nonblocking(true)?;
    let addr: SocketAddr = listener.local_addr()?;

    trace.write_start(&cfg, addr)?;
    let ready_file = cfg.trace.ready_file.clone();
    let proxy = Arc::new(Proxy { cfg, key, client, trace: trace.clone(), seq: AtomicU64::new(0) });

    let make_svc = make_service_fn(move |_| {
        let proxy = proxy.clone();
        async move {
            Ok::<_, std::convert::Infallible>(service_fn(move |req| {
                let proxy = proxy.clone();
                async move { Ok::<_, std::convert::Infallible>(handle(proxy, req).await) }
            }))
        }
    });

    let (reason_tx, reason_rx) = tokio::sync::oneshot::channel::<&'static str>();
    let server = Server::from_tcp(listener)?
        .serve(make_svc)
        .with_graceful_shutdown(async move {
            let reason = shutdown.await;
            let _ = reason_tx.send(reason);
        });
    let server = tokio::spawn(server);

    std::fs::write(&ready_file, format!("{addr}\n"))
        .with_context(|| format!("cannot write ready file {}", ready_file.display()))?;
    eprintln!("clanker-proxy: listening on {addr}");

    let reason = reason_rx.await.unwrap_or("server_error");
    match tokio::time::timeout(SHUTDOWN_GRACE, server).await {
        Ok(Ok(Err(e))) => eprintln!("clanker-proxy: server error: {e}"),
        Ok(Err(e)) => eprintln!("clanker-proxy: server task failed: {e}"),
        Err(_) => eprintln!("clanker-proxy: calls still running after {SHUTDOWN_GRACE:?}; stopping anyway"),
        Ok(Ok(Ok(()))) => {}
    }
    let _ = std::fs::remove_file(&ready_file);
    trace.write_end(reason)
}

fn error_response(status: StatusCode, kind: &str, message: &str, code: Option<&str>) -> Response<Body> {
    let body = json!({"error": {"type": kind, "code": code, "message": message}});
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("valid response")
}

async fn read_body(body: &mut Body) -> std::result::Result<Vec<u8>, (StatusCode, String)> {
    let mut buf = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| (StatusCode::BAD_REQUEST, format!("cannot read request body: {e}")))?;
        if buf.len() + chunk.len() > MAX_REQUEST_BYTES {
            return Err((StatusCode::PAYLOAD_TOO_LARGE,
                        format!("request body larger than {MAX_REQUEST_BYTES} bytes")));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Complete a call that ends before reaching the provider, and return its response.
fn finish_early(steps: &mut Steps, call: &mut Call, outcome: Outcome, status: StatusCode,
                response: Response<Body>) -> Response<Body> {
    call.outcome = outcome;
    call.response.status = Some(status.as_u16());
    steps.on_complete(call);
    response
}

async fn handle(proxy: Arc<Proxy>, req: Request<Body>) -> Response<Body> {
    let (method, path) = (req.method().clone(), req.uri().path().to_owned());
    if method == Method::GET && path == "/health" {
        return Response::new(Body::from("ok"));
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
    builder.body(Body::wrap_stream(stream)).expect("valid response")
}

type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// Pass the provider's response thorugh to the client showng each chunk to the steps.
/// This completes the call exactly once, either at the end of the response, on an 
/// error, or when the client drops.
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
