//! mockmcp: a small, deterministic MCP server used as the origin in tests and benchmarks.
//!
//!   mockmcp http <port> [--name N] [--tools K] [--era legacy|modern|dual] [--session] [--sse-only]
//!   mockmcp stdio       [--name N] [--tools K] [--era legacy|modern|dual]
//!
//! It speaks the legacy era (initialize handshake, 2025-11-25 and earlier) and the
//! modern era (2026-07-28, per-request metadata). Every answer is a pure function of
//! the request, so a test can compare "direct" against "through a gateway".

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::{Frame, Incoming};
use hyper::{Request, Response, StatusCode};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

const MODERN: &str = "2026-07-28";
const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Clone, Copy, PartialEq)]
enum Era {
    Legacy,
    Modern,
    Dual,
}

static SSE: std::sync::Mutex<std::collections::BTreeMap<u64, tokio::sync::mpsc::Sender<Result<Frame<Bytes>, Infallible>>>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
static SSE_NEXT: AtomicU64 = AtomicU64::new(1);

struct Cfg {
    /// Only the old HTTP+SSE transport at /sse; /mcp answers 404.
    sse_only: bool,
    name: String,
    tools: usize,
    era: Era,
    session: bool,
    calls: AtomicU64,
}

type Body = http_body_util::combinators::BoxBody<Bytes, Infallible>;

fn full(s: impl Into<Bytes>) -> Body {
    Full::new(s.into()).boxed()
}

fn tool_defs(cfg: &Cfg) -> Vec<Value> {
    let mut v = vec![
        json!({"name":"echo","description":"Return the message unchanged.","inputSchema":{"type":"object","properties":{"message":{"type":"string","description":"Text to return"}},"required":["message"]}}),
        json!({"name":"add","description":"Add two numbers.","inputSchema":{"type":"object","properties":{"a":{"type":"number"},"b":{"type":"number"}},"required":["a","b"]},"outputSchema":{"type":"object","properties":{"sum":{"type":"number"}},"required":["sum"]}}),
        json!({"name":"big","description":"Return a text of the given size in bytes.","inputSchema":{"type":"object","properties":{"bytes":{"type":"integer","minimum":0,"maximum":4000000}},"required":["bytes"]}}),
        json!({"name":"slow","description":"Wait, and report progress in steps.","inputSchema":{"type":"object","properties":{"ms":{"type":"integer"},"steps":{"type":"integer"}},"required":["ms"]}}),
        json!({"name":"whoami","description":"Return the name of this server.","inputSchema":{"type":"object","properties":{}},"annotations":{"readOnlyHint":true}}),
        json!({"name":"fail","description":"Always return a tool error.","inputSchema":{"type":"object","properties":{}}}),
        json!({"name":"unicode","description":"Retorna texto com acentuação: ação, coração, 日本語, 🙂.","inputSchema":{"type":"object","properties":{"texto":{"type":"string"}}}}),
    ];
    for i in 0..cfg.tools {
        v.push(json!({
            "name": format!("tool_{i:03}"),
            "title": format!("Filler tool {i}"),
            "description": format!("Filler tool number {i} of server {}. It takes a query and a limit, and it returns one deterministic line of text. Use it to measure the cost of a large tool list.", cfg.name),
            "inputSchema": {"type":"object","properties":{
                "query":{"type":"string","description":"Search words"},
                "limit":{"type":"integer","minimum":1,"maximum":100,"default":10},
                "filters":{"type":"object","properties":{"tag":{"type":"string"},"since":{"type":"string","format":"date"}}}
            },"required":["query"]}
        }));
    }
    v
}

fn text(s: impl Into<String>) -> Value {
    json!({"content":[{"type":"text","text":s.into()}]})
}

/// Returns Ok(result) or Err((code, message)). `slow` is handled by the caller.
fn call_tool(cfg: &Cfg, name: &str, args: &Value) -> Result<Value, (i64, String)> {
    let n = cfg.calls.fetch_add(1, Ordering::Relaxed) + 1;
    if let Ok(f) = std::env::var("MOCK_CALLS_FILE") {
        let _ = std::fs::write(f, n.to_string());
    }
    match name {
        "echo" => Ok(text(args.get("message").and_then(|v| v.as_str()).unwrap_or(""))),
        "add" => {
            let a = args.get("a").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let b = args.get("b").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let s = a + b;
            Ok(json!({"content":[{"type":"text","text":format!("{s}")}],"structuredContent":{"sum":s}}))
        }
        "big" => {
            let n = args.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0).min(4_000_000) as usize;
            Ok(text("x".repeat(n)))
        }
        "slow" => Ok(text(format!("waited {}", args.get("ms").and_then(|v| v.as_u64()).unwrap_or(0)))),
        "whoami" => Ok(text(cfg.name.clone())),
        "fail" => Ok(json!({"content":[{"type":"text","text":"this tool always fails"}],"isError":true})),
        "unicode" => Ok(text(format!("ação: {} — 日本語 🙂", args.get("texto").and_then(|v| v.as_str()).unwrap_or("")))),
        n if n.starts_with("tool_") && n[5..].parse::<usize>().map(|i| i < cfg.tools).unwrap_or(false) => Ok(text(format!(
            "{}:{}:{}:{}",
            cfg.name,
            n,
            args.get("query").and_then(|v| v.as_str()).unwrap_or(""),
            args.get("limit").and_then(|v| v.as_i64()).unwrap_or(10)
        ))),
        _ => Err((-32602, format!("Unknown tool: {name}"))),
    }
}

fn is_modern(params: &Value) -> bool {
    params.pointer("/_meta/io.modelcontextprotocol~1protocolVersion").is_some()
}

/// Add the fields that the modern era requires on a result.
fn finish(mut result: Value, modern: bool, cacheable: bool, cfg: &Cfg) -> Value {
    if modern {
        let o = result.as_object_mut().unwrap();
        o.insert("resultType".into(), json!("complete"));
        if cacheable {
            o.insert("ttlMs".into(), json!(60000));
            o.insert("cacheScope".into(), json!("public"));
        }
        o.insert("_meta".into(), json!({"io.modelcontextprotocol/serverInfo":{"name":cfg.name,"version":"1.0.0"}}));
    } else if matches!(cfg.era, Era::Dual) {
        // The real servers of 2026 (TypeScript and Python SDK) send this to legacy clients too.
        result.as_object_mut().unwrap().insert("_meta".into(), json!({"io.modelcontextprotocol/serverInfo":{"name":cfg.name,"version":"1.0.0"}}));
    }
    result
}

/// Handle one request that is not `slow`. Returns Ok(result) or Err((code, message, data)).
fn handle(cfg: &Cfg, method: &str, params: &Value) -> Result<Value, (i64, String, Value)> {
    let modern = is_modern(params);
    if modern {
        if cfg.era == Era::Legacy {
            // A legacy server does not know the modern methods; it ignores _meta.
            if method == "server/discover" || method == "subscriptions/listen" {
                return Err((-32601, format!("Method not found: {method}"), Value::Null));
            }
        } else {
            let v = params.pointer("/_meta/io.modelcontextprotocol~1protocolVersion").and_then(|v| v.as_str()).unwrap_or("");
            if v != MODERN {
                return Err((-32022, "Unsupported protocol version".into(), json!({"supported":[MODERN],"requested":v})));
            }
        }
    } else if cfg.era == Era::Modern {
        return Err((-32602, format!("This server supports only protocol versions: {MODERN}"), Value::Null));
    }
    let modern = modern && cfg.era != Era::Legacy;
    let caps = json!({"tools":{"listChanged":false},"resources":{},"prompts":{}});
    let r = match method {
        "initialize" => {
            let want = params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or("");
            let ver = if LEGACY.contains(&want) { want } else { LEGACY[0] };
            return Ok(json!({"protocolVersion":ver,"capabilities":caps,"serverInfo":{"name":cfg.name,"version":"1.0.0"},"instructions":format!("Mock server {}.", cfg.name)}));
        }
        "server/discover" => {
            let mut versions = vec![MODERN];
            if cfg.era == Era::Dual {
                versions.extend_from_slice(LEGACY);
            }
            return Ok(finish(json!({"supportedVersions":versions,"capabilities":caps,"instructions":format!("Mock server {}.", cfg.name)}), true, true, cfg));
        }
        "ping" if !modern => json!({}),
        "tools/list" => return Ok(finish(json!({"tools":tool_defs(cfg)}), modern, true, cfg)),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let null = json!({});
            let args = params.get("arguments").unwrap_or(&null);
            call_tool(cfg, name, args).map_err(|(c, m)| (c, m, Value::Null))?
        }
        "resources/list" => {
            return Ok(finish(json!({"resources":[
                {"uri":format!("mock://{}/readme",cfg.name),"name":"readme","mimeType":"text/plain"},
                {"uri":format!("mock://{}/data.json",cfg.name),"name":"data","mimeType":"application/json"}]}), modern, true, cfg));
        }
        "resources/templates/list" => {
            return Ok(finish(json!({"resourceTemplates":[{"uriTemplate":format!("mock://{}/item/{{id}}",cfg.name),"name":"item","mimeType":"text/plain"}]}), modern, true, cfg));
        }
        "resources/read" => {
            let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
            let pre = format!("mock://{}/", cfg.name);
            if !uri.starts_with(&pre) {
                // The legacy code is -32002. The real servers of 2026 answer -32602 in both eras.
                return Err((if cfg.era == Era::Legacy { -32002 } else { -32602 }, "Resource not found".into(), json!({"uri":uri})));
            }
            return Ok(finish(json!({"contents":[{"uri":uri,"mimeType":"text/plain","text":format!("content of {uri}")}]}), modern, true, cfg));
        }
        "prompts/list" => {
            return Ok(finish(json!({"prompts":[{"name":"greet","description":"Greet a person.","arguments":[{"name":"who","required":true}]}]}), modern, true, cfg));
        }
        "prompts/get" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name != "greet" {
                return Err((-32602, format!("Unknown prompt: {name}"), Value::Null));
            }
            let who = params.pointer("/arguments/who").and_then(|v| v.as_str()).unwrap_or("world");
            json!({"description":"Greet a person.","messages":[{"role":"user","content":{"type":"text","text":format!("Say hello to {who} from {}.", cfg.name)}}]})
        }
        _ => return Err((-32601, format!("Method not found: {method}"), Value::Null)),
    };
    Ok(finish(r, modern, false, cfg))
}

fn rpc_ok(id: &Value, result: Value) -> String {
    json!({"jsonrpc":"2.0","id":id,"result":result}).to_string()
}

fn rpc_err(id: &Value, e: (i64, String, Value)) -> String {
    let mut err = json!({"code":e.0,"message":e.1});
    if !e.2.is_null() {
        err["data"] = e.2;
    }
    json!({"jsonrpc":"2.0","id":id,"error":err}).to_string()
}

/// The steps of a `slow` call: the progress notifications to send, then the wait per step.
fn slow_plan(params: &Value) -> (u64, u64, Option<Value>) {
    let ms = params.pointer("/arguments/ms").and_then(|v| v.as_u64()).unwrap_or(0).min(60_000);
    let steps = params.pointer("/arguments/steps").and_then(|v| v.as_u64()).unwrap_or(1).clamp(1, 100);
    (ms, steps, params.pointer("/_meta/progressToken").cloned())
}

fn progress(token: &Value, i: u64, steps: u64) -> String {
    json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":token,"progress":i,"total":steps,"message":format!("step {i} of {steps}")}}).to_string()
}

async fn http(cfg: Arc<Cfg>, req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
    let resp = |st: StatusCode, ct: &str, b: Body| Response::builder().status(st).header("content-type", ct).body(b).unwrap();
    // The number of tool calls that reached this server. Tests use it to prove that a
    // refused call never arrived.
    if req.uri().path() == "/calls" {
        return Ok(resp(StatusCode::OK, "text/plain", full(cfg.calls.load(Ordering::Relaxed).to_string())));
    }
    // The old HTTP+SSE transport (2024-11-05): GET /sse opens the stream and names the
    // address for the messages; each POST there is answered on the stream.
    if req.uri().path() == "/sse" && req.method() == hyper::Method::GET {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(64);
        let sid = SSE_NEXT.fetch_add(1, Ordering::Relaxed);
        let _ = tx.send(Ok(Frame::data(Bytes::from(format!("event: endpoint\ndata: /messages?sid={sid}\n\n"))))).await;
        SSE.lock().unwrap().insert(sid, tx);
        return Ok(resp(StatusCode::OK, "text/event-stream", BodyExt::boxed(RxStream(rx))));
    }
    if req.uri().path() == "/messages" && req.method() == hyper::Method::POST {
        let sid: u64 = req.uri().query().and_then(|q| q.strip_prefix("sid=")).and_then(|v| v.parse().ok()).unwrap_or(0);
        let Some(tx) = SSE.lock().unwrap().get(&sid).cloned() else { return Ok(resp(StatusCode::NOT_FOUND, "text/plain", full("no such session"))) };
        let body = req.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
        let Ok(msg) = serde_json::from_slice::<Value>(&body) else { return Ok(resp(StatusCode::BAD_REQUEST, "text/plain", full("bad json"))) };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        if !id.is_null() {
            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let params = msg.get("params").cloned().unwrap_or(json!({}));
            tokio::spawn(async move {
                let send = |s: String| {
                    let tx = tx.clone();
                    async move {
                        let _ = tx.send(Ok(Frame::data(Bytes::from(format!("event: message\ndata: {s}\n\n"))))).await;
                    }
                };
                if method == "tools/call" && params.get("name").and_then(|v| v.as_str()) == Some("slow") {
                    let (ms, steps, token) = slow_plan(&params);
                    for i in 1..=steps {
                        tokio::time::sleep(std::time::Duration::from_millis(ms / steps)).await;
                        if let Some(t) = &token {
                            send(progress(t, i, steps)).await;
                        }
                    }
                    send(rpc_ok(&id, call_tool(&cfg, "slow", params.get("arguments").unwrap_or(&json!({}))).unwrap())).await;
                    return;
                }
                send(match handle(&cfg, &method, &params) {
                    Ok(r) => rpc_ok(&id, r),
                    Err(e) => rpc_err(&id, e),
                })
                .await;
            });
        }
        return Ok(Response::builder().status(StatusCode::ACCEPTED).body(full("")).unwrap());
    }
    if cfg.sse_only {
        return Ok(resp(StatusCode::NOT_FOUND, "text/plain", full("not found")));
    }
    if req.uri().path() != "/mcp" {
        return Ok(resp(StatusCode::NOT_FOUND, "text/plain", full("not found")));
    }
    if req.method() != hyper::Method::POST {
        return Ok(resp(StatusCode::METHOD_NOT_ALLOWED, "text/plain", full("")));
    }
    let hver = req.headers().get("mcp-protocol-version").and_then(|v| v.to_str().ok()).map(str::to_string);
    let hmethod = req.headers().get("mcp-method").and_then(|v| v.to_str().ok()).map(str::to_string);
    let hname = req.headers().get("mcp-name").and_then(|v| v.to_str().ok()).map(str::to_string);
    let body = req.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return Ok(resp(StatusCode::BAD_REQUEST, "application/json", full(rpc_err(&Value::Null, (-32700, "Parse error".into(), Value::Null))))),
    };
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let null = json!({});
    let params = msg.get("params").unwrap_or(&null);
    if id.is_null() {
        return Ok(Response::builder().status(StatusCode::ACCEPTED).body(full("")).unwrap());
    }
    // Modern requests must mirror the body in the headers.
    if is_modern(params) && cfg.era != Era::Legacy {
        let name = params.get("name").or_else(|| params.get("uri")).and_then(|v| v.as_str());
        let need_name = matches!(method.as_str(), "tools/call" | "resources/read" | "prompts/get");
        let bad = hver.as_deref() != params.pointer("/_meta/io.modelcontextprotocol~1protocolVersion").and_then(|v| v.as_str())
            || hmethod.as_deref() != Some(method.as_str())
            || (need_name && hname.as_deref() != name && !hname.as_deref().unwrap_or("").starts_with("=?base64?"));
        if bad {
            return Ok(resp(StatusCode::BAD_REQUEST, "application/json", full(rpc_err(&id, (-32020, "Header mismatch".into(), Value::Null)))));
        }
    }
    if method == "tools/call" && params.get("name").and_then(|v| v.as_str()) == Some("slow") {
        let (ms, steps, token) = slow_plan(params);
        let modern = is_modern(params) && cfg.era != Era::Legacy;
        let result = finish(call_tool(&cfg, "slow", params.get("arguments").unwrap_or(&null)).unwrap(), modern, false, &cfg);
        if let Some(token) = token {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(8);
            tokio::spawn(async move {
                for i in 1..=steps {
                    tokio::time::sleep(std::time::Duration::from_millis(ms / steps)).await;
                    let ev = format!("event: message\ndata: {}\n\n", progress(&token, i, steps));
                    if tx.send(Ok(Frame::data(Bytes::from(ev)))).await.is_err() {
                        return;
                    }
                }
                let ev = format!("event: message\ndata: {}\n\n", rpc_ok(&id, result));
                let _ = tx.send(Ok(Frame::data(Bytes::from(ev)))).await;
            });
            let stream = RxStream(rx);
            return Ok(resp(StatusCode::OK, "text/event-stream", BodyExt::boxed(stream)));
        }
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        return Ok(resp(StatusCode::OK, "application/json", full(rpc_ok(&id, result))));
    }
    let out = handle(&cfg, &method, params);
    let mut b = Response::builder().header("content-type", "application/json");
    if method == "initialize" && cfg.session && out.is_ok() {
        b = b.header("mcp-session-id", "mock-session-1");
    }
    Ok(match out {
        Ok(r) => b.status(StatusCode::OK).body(full(rpc_ok(&id, r))).unwrap(),
        Err(e) => {
            let st = match e.0 {
                -32601 if is_modern(params) && cfg.era != Era::Legacy => StatusCode::NOT_FOUND,
                -32020 | -32021 | -32022 => StatusCode::BAD_REQUEST,
                _ => StatusCode::OK,
            };
            b.status(st).body(full(rpc_err(&id, e))).unwrap()
        }
    })
}

struct RxStream(tokio::sync::mpsc::Receiver<Result<Frame<Bytes>, Infallible>>);
impl hyper::body::Body for RxStream {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0.poll_recv(cx)
    }
}

async fn stdio(cfg: Arc<Cfg>) {
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let out = Arc::new(tokio::sync::Mutex::new(tokio::io::stdout()));
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        if id.is_null() {
            continue;
        }
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let cfg = cfg.clone();
        let out = out.clone();
        tokio::spawn(async move {
            let write = |s: String| {
                let out = out.clone();
                async move {
                    let mut o = out.lock().await;
                    let _ = o.write_all(s.as_bytes()).await;
                    let _ = o.write_all(b"\n").await;
                    let _ = o.flush().await;
                }
            };
            if method == "tools/call" && params.get("name").and_then(|v| v.as_str()) == Some("slow") {
                let (ms, steps, token) = slow_plan(&params);
                let modern = is_modern(&params) && cfg.era != Era::Legacy;
                for i in 1..=steps {
                    tokio::time::sleep(std::time::Duration::from_millis(ms / steps)).await;
                    if let Some(t) = &token {
                        write(progress(t, i, steps)).await;
                    }
                }
                let r = finish(call_tool(&cfg, "slow", params.get("arguments").unwrap_or(&json!({}))).unwrap(), modern, false, &cfg);
                write(rpc_ok(&id, r)).await;
                return;
            }
            let s = match handle(&cfg, &method, &params) {
                Ok(r) => rpc_ok(&id, r),
                Err(e) => rpc_err(&id, e),
            };
            write(s).await;
        });
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cfg = Cfg { sse_only: false, name: "mock".into(), tools: 0, era: Era::Dual, session: false, calls: AtomicU64::new(0) };
    let mut port = 0u16;
    let mut i = 1;
    let mode = args.first().cloned().unwrap_or_default();
    if mode == "http" {
        port = args.get(1).and_then(|p| p.parse().ok()).expect("port");
        i = 2;
    }
    while i < args.len() {
        match args[i].as_str() {
            "--name" => { cfg.name = args[i + 1].clone(); i += 1 }
            "--tools" => { cfg.tools = args[i + 1].parse().unwrap(); i += 1 }
            "--era" => { cfg.era = match args[i + 1].as_str() { "legacy" => Era::Legacy, "modern" => Era::Modern, _ => Era::Dual }; i += 1 }
            "--session" => cfg.session = true,
            "--sse-only" => {
                cfg.sse_only = true;
                cfg.era = Era::Legacy;
            }
            a => panic!("unknown argument {a}"),
        }
        i += 1;
    }
    let cfg = Arc::new(cfg);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async move {
        match mode.as_str() {
            "stdio" => stdio(cfg).await,
            "http" => {
                let l = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
                eprintln!("mockmcp {} on http://127.0.0.1:{port}/mcp", cfg.name);
                loop {
                    let Ok((s, _)) = l.accept().await else { continue };
                    let _ = s.set_nodelay(true);
                    let cfg = cfg.clone();
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(move |r| http(cfg.clone(), r));
                        let _ = hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(s), svc).await;
                    });
                }
            }
            _ => eprintln!("usage: mockmcp http <port> | stdio  [--name N] [--tools K] [--era legacy|modern|dual] [--session]"),
        }
    });
}
