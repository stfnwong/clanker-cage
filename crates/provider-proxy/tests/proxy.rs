//! End-to-end tests: the proxy runs in-process against a fake provider.
//! No Docker or network access needed.
//!
//! The fake provider picks its behaviour from the request's "model" field:
//!   fake-sse   streamed response, sent in small pieces, ending with usage
//!   fake-json  one JSON body with usage
//!   fake-500   HTTP 500 with an error body
//!   fake-slow  first chunk, then a long pause (to test a client going away)

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use clanker_provider_proxy::{config::Config, server};
use futures_util::{stream, StreamExt};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

const KEY: &str = "sk-test-not-a-real-key";

fn deepseek_usage() -> Value {
    json!({"prompt_tokens": 569, "completion_tokens": 37, "total_tokens": 606,
           "prompt_tokens_details": {"cached_tokens": 512},
           "prompt_cache_hit_tokens": 512, "prompt_cache_miss_tokens": 57})
}

fn sse_body() -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": "Hel"}, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {"content": "lo"}, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": deepseek_usage()}),
    )
}

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    authorization: Option<String>,
    call_id_forwarded: bool,
    body: Vec<u8>,
}

type Body = UnsyncBoxBody<Bytes, Infallible>;

fn full(data: impl Into<Bytes>) -> Body {
    Full::new(data.into()).boxed_unsync()
}

fn streamed(pieces: impl futures_util::Stream<Item = Bytes> + Send + 'static) -> Body {
    StreamBody::new(pieces.map(|b| Ok(Frame::data(b)))).boxed_unsync()
}

async fn respond(seen: Arc<Mutex<Vec<Seen>>>, req: Request<Incoming>) -> Response<Body> {
    let path = req.uri().path().to_owned();
    let authorization = req.headers().get("authorization")
        .map(|v| v.to_str().unwrap().to_owned());
    let call_id_forwarded = req.headers().contains_key("x-clanker-call-id");
    let body = req.into_body().collect().await.unwrap().to_bytes().to_vec();
    let model = serde_json::from_slice::<Value>(&body).ok()
        .and_then(|v| v["model"].as_str().map(str::to_owned))
        .unwrap_or_default();
    seen.lock().unwrap().push(Seen { path, authorization, call_id_forwarded, body });

    match model.as_str() {
        "fake-sse" => {
            let pieces: Vec<Bytes> = sse_body().into_bytes()
                .chunks(11).map(Bytes::copy_from_slice).collect();
            Response::builder().header("content-type", "text/event-stream")
                .body(streamed(stream::iter(pieces))).unwrap()
        }
        "fake-json" => Response::builder().header("content-type", "application/json")
            .body(full(json!({
                "choices": [{"message": {"content": "x"}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 2},
            }).to_string())).unwrap(),
        "fake-500" => Response::builder().status(500)
            .header("content-type", "application/json")
            .body(full(r#"{"error":{"message":"provider fell over"}}"#)).unwrap(),
        "fake-slow" => {
            // Stream one chunk, then a pause long enough for the client to go away.
            let first = stream::once(async { Bytes::from("data: {\"choices\":[]}\n\n") });
            let rest = stream::once(async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Bytes::from("data: [DONE]\n\n")
            });
            Response::builder().header("content-type", "text/event-stream")
                .body(streamed(first.chain(rest))).unwrap()
        }
        other => panic!("fake provider: unexpected model {other:?}"),
    }
}

async fn fake_provider(seen: Arc<Mutex<Vec<Seen>>>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let seen = seen.clone();
            let service = service_fn(move |req| {
                let seen = seen.clone();
                async move { Ok::<_, Infallible>(respond(seen, req).await) }
            });
            tokio::spawn(hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service));
        }
    });
    addr
}

struct Running {
    dir: tempfile::TempDir,
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Running {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
    fn trace_path(&self) -> PathBuf {
        self.dir.path().join("trace.jsonl")
    }
    async fn stop(mut self) -> (Vec<Value>, tempfile::TempDir) {
        let trace_path = self.trace_path();
        self.stop.take().unwrap().send(()).unwrap();
        self.task.await.unwrap().unwrap();
        (read_trace(&trace_path), self.dir)
    }
}

fn read_trace(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path).unwrap().lines()
        .map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn config_text(dir: &Path, base_url: &str) -> String {
    format!(
        r#"
        session_id = "test-session"
        listen = "127.0.0.1:0"
        [upstream]
        provider = "deepseek"
        base_url = "{base_url}"
        key_file = "{key}"
        timeout_s = 5
        [trace]
        path = "{trace}"
        ready_file = "{ready}"
        "#,
        key = dir.join("provider.key").display(),
        trace = dir.join("trace.jsonl").display(),
        ready = dir.join("ready").display(),
    )
}

async fn start_proxy(base_url: &str) -> Running {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("provider.key"), format!("{KEY}\n")).unwrap();
    let cfg = Config::parse(&config_text(dir.path(), base_url)).unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(server::run(cfg, async move {
        let _ = stopped.await;
        "test"
    }));
    // Wait for the ready file, as the CLI will.
    let ready = dir.path().join("ready");
    let mut addr = None;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&ready) {
            addr = Some(text.trim().parse().unwrap());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Running { dir, addr: addr.expect("proxy never became ready"), stop: Some(stop), task }
}

async fn start() -> (Running, Arc<Mutex<Vec<Seen>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = fake_provider(seen.clone()).await;
    (start_proxy(&format!("http://{provider}/v1")).await, seen)
}

fn calls(trace: &[Value]) -> Vec<&Value> {
    trace.iter().filter(|r| r["kind"] == "llm_call").collect()
}

// ─── tests ──────────────────────────────────────────────────────

#[tokio::test]
async fn streamed_call_is_forwarded_unchanged_and_recorded() {
    let (proxy, seen) = start().await;
    let body = json!({"model": "fake-sse", "stream": true,
                      "messages": [{"role": "system", "content": "s"}, {"role": "user", "content": "hi"}],
                      "tools": [{"type": "function"}]}).to_string();

    let resp = reqwest::Client::new().post(proxy.url("/chat/completions"))
        .header("x-clanker-call-id", "call-abc")
        .body(body.clone()).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
    assert_eq!(resp.text().await.unwrap(), sse_body(), "client must get the provider's bytes exactly");

    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/v1/chat/completions");
        assert_eq!(seen[0].authorization.as_deref(), Some(&*format!("Bearer {KEY}")));
        assert_eq!(seen[0].body, body.as_bytes(), "provider must get the agent's bytes exactly");
        assert!(!seen[0].call_id_forwarded, "clanker's own header shouldn't reach the provider");
    }

    let trace_path = proxy.trace_path();
    let (trace, _dir) = proxy.stop().await;
    let kinds: Vec<&str> = trace.iter().map(|r| r["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["proxy_start", "llm_call", "proxy_end"]);
    for r in &trace {
        assert_eq!(r["schema"], "clanker.proxy.trace/1");
        assert_eq!(r["session_id"], "test-session");
    }
    assert_eq!(trace[0]["upstream"]["provider"], "deepseek");

    let c = &trace[1];
    assert_eq!(c["seq"], 1);
    assert_eq!(c["call_id"], "call-abc");
    assert_eq!(c["outcome"], "forwarded");
    assert_eq!(c["request"]["model"], "fake-sse");
    assert_eq!(c["request"]["stream"], true);
    assert_eq!(c["request"]["message_count"], 2);
    assert_eq!(c["request"]["tool_count"], 1);
    assert_eq!(c["request"]["bytes"], body.len());
    assert_eq!(c["request"]["sha256"], hex::encode(Sha256::digest(body.as_bytes())));
    assert_eq!(c["response"]["status"], 200);
    assert_eq!(c["response"]["bytes"], sse_body().len());
    assert_eq!(c["response"]["finish_reason"], "stop");
    assert_eq!(c["usage"]["input_tokens"], 569);
    assert_eq!(c["usage"]["output_tokens"], 37);
    assert_eq!(c["usage"]["cache_read_tokens"], 512);
    assert_eq!(c["usage"]["raw"], deepseek_usage());
    assert_eq!(c["decision"], json!({"action": "allow", "rule": null, "reason": null}));
    assert_eq!(c["changes"], json!([]));
    assert!(c["ttfb_ms"].is_u64() && c["duration_ms"].is_u64());
    assert_eq!(c["session_totals"]["calls"], 1);
    assert_eq!(c["session_totals"]["input_tokens"], 569);

    assert_eq!(trace[2]["reason"], "test");
    assert_eq!(trace[2]["session_totals"]["output_tokens"], 37);

    let raw = std::fs::read_to_string(trace_path).unwrap();
    assert!(!raw.contains(KEY), "the API key must never be written to the trace");
}

#[tokio::test]
async fn non_streamed_json_call_records_usage() {
    let (proxy, _) = start().await;
    let resp = reqwest::Client::new().post(proxy.url("/chat/completions"))
        .json(&json!({"model": "fake-json", "messages": []})).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let (trace, _dir) = proxy.stop().await;
    let c = calls(&trace)[0];
    assert_eq!(c["usage"]["input_tokens"], 10);
    assert_eq!(c["response"]["finish_reason"], "tool_calls");
    assert_eq!(c["call_id"], Value::Null);
}

#[tokio::test]
async fn health_is_served_but_not_recorded_and_other_paths_get_404() {
    let (proxy, seen) = start().await;
    let client = reqwest::Client::new();
    let health = client.get(proxy.url("/health")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "ok");

    assert_eq!(client.get(proxy.url("/v1/models")).send().await.unwrap().status(), 404);
    assert_eq!(client.post(proxy.url("/v1/embeddings")).body("{}").send().await.unwrap().status(), 404);
    assert_eq!(client.get(proxy.url("/chat/completions")).send().await.unwrap().status(), 404);
    assert!(seen.lock().unwrap().is_empty(), "nothing may reach the provider");

    let (trace, _dir) = proxy.stop().await;
    let c = calls(&trace);
    assert_eq!(c.len(), 3, "the three 404s are recorded; /health isn't");
    assert!(c.iter().all(|r| r["outcome"] == "not_found" && r["response"]["status"] == 404));
    assert_eq!(c.iter().map(|r| r["seq"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(c[0]["request"]["path"], "/v1/models");
}

#[tokio::test]
async fn bad_request_bodies_are_refused_and_recorded() {
    let (proxy, seen) = start().await;
    let client = reqwest::Client::new();
    for body in ["not json", "[1, 2]"] {
        let resp = client.post(proxy.url("/chat/completions")).body(body).send().await.unwrap();
        assert_eq!(resp.status(), 400);
        let err: Value = resp.json().await.unwrap();
        assert_eq!(err["error"]["type"], "bad_request");
    }
    assert!(seen.lock().unwrap().is_empty());
    let (trace, _dir) = proxy.stop().await;
    let c = calls(&trace);
    assert_eq!(c.len(), 2);
    assert!(c.iter().all(|r| r["outcome"] == "bad_request"));
    assert!(c[0]["request"]["sha256"].is_string(), "unparseable bodies are still identified");
}

#[tokio::test]
async fn provider_errors_are_passed_through() {
    let (proxy, _) = start().await;
    let resp = reqwest::Client::new().post(proxy.url("/chat/completions"))
        .json(&json!({"model": "fake-500"})).send().await.unwrap();
    assert_eq!(resp.status(), 500);
    assert!(resp.text().await.unwrap().contains("provider fell over"));
    let (trace, _dir) = proxy.stop().await;
    let c = calls(&trace)[0];
    assert_eq!(c["outcome"], "forwarded", "the provider answered; its status is recorded");
    assert_eq!(c["response"]["status"], 500);
    assert!(c["usage"].is_null());
}

#[tokio::test]
async fn unreachable_provider_gives_502() {
    // Bind and drop a listener to get a port with nothing on it.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let proxy = start_proxy(&format!("http://127.0.0.1:{port}/v1")).await;
    let resp = reqwest::Client::new().post(proxy.url("/chat/completions"))
        .json(&json!({"model": "m"})).send().await.unwrap();
    assert_eq!(resp.status(), 502);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["type"], "upstream_error");
    let (trace, _dir) = proxy.stop().await;
    let c = calls(&trace)[0];
    assert_eq!(c["outcome"], "upstream_error");
    assert!(c["response"]["error"].as_str().unwrap().contains("cannot reach provider"));
    assert_eq!(trace.last().unwrap()["session_totals"]["upstream_errors"], 1);
}

#[tokio::test]
async fn client_going_away_mid_stream_is_recorded() {
    let (proxy, _) = start().await;
    let mut resp = reqwest::Client::new().post(proxy.url("/chat/completions"))
        .json(&json!({"model": "fake-slow", "stream": true})).send().await.unwrap();
    let first = resp.chunk().await.unwrap().unwrap();
    assert!(first.starts_with(b"data:"));
    drop(resp);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let (trace, _dir) = proxy.stop().await;
    let c = calls(&trace);
    assert_eq!(c.len(), 1, "exactly one record per call");
    assert_eq!(c[0]["outcome"], "client_disconnected");
}

#[tokio::test]
async fn missing_key_file_stops_startup_without_ready_file() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::parse(&config_text(dir.path(), "http://127.0.0.1:1/v1")).unwrap();
    let err = server::run(cfg, async { "test" }).await.unwrap_err();
    assert!(format!("{err:#}").contains("cannot read API key file"), "{err:#}");
    assert!(!dir.path().join("ready").exists());
}

#[tokio::test]
async fn stale_ready_file_is_replaced_and_removed_on_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("provider.key"), KEY).unwrap();
    // Left behind by a proxy that was killed -  this should not be mistaken for readiness.
    std::fs::write(dir.path().join("ready"), "127.0.0.1:9\n").unwrap();
    let cfg = Config::parse(&config_text(dir.path(), "http://127.0.0.1:1/v1")).unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(server::run(cfg, async move { let _ = stopped.await; "test" }));

    let ready = dir.path().join("ready");
    let mut addr = String::new();
    for _ in 0..100 {
        addr = std::fs::read_to_string(&ready).unwrap_or_default();
        if !addr.is_empty() && addr.trim() != "127.0.0.1:9" { break; }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let addr: SocketAddr = addr.trim().parse().unwrap();
    assert_ne!(addr.port(), 9, "the stale address must have been replaced");
    let health = reqwest::get(format!("http://{addr}/health")).await.unwrap();
    assert_eq!(health.status(), 200, "the address in the ready file must be the live proxy");

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert!(!ready.exists(), "the ready file must not outlive the proxy");
}

#[tokio::test]
async fn restarting_on_the_same_trace_appends() {
    let (proxy, seen) = start().await;
    let dir = proxy.dir.path().to_owned();
    let (_, kept) = proxy.stop().await;
    // Second run against the same directory as a resumed session would do.
    let cfg = Config::parse(&config_text(&dir, "http://127.0.0.1:1/v1")).unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(server::run(cfg, async move { let _ = stopped.await; "test" }));
    for _ in 0..100 {
        if dir.join("ready").exists() { break; }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    let kinds: Vec<String> = read_trace(&dir.join("trace.jsonl")).iter()
        .map(|r| r["kind"].as_str().unwrap().to_owned()).collect();
    assert_eq!(kinds, ["proxy_start", "proxy_end", "proxy_start", "proxy_end"]);
    drop((kept, seen));
}
