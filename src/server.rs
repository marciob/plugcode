//! The HTTP side: one Streamable HTTP endpoint per configured endpoint, at `/mcp/<name>`.
//!
//! Security rules, all on by default:
//! - an endpoint answers only a request with its own token;
//! - a wrong token and a wrong endpoint name get the same answer;
//! - a request with an `Origin` header that is not permitted is refused (DNS rebinding).

use crate::gateway::{self, App, Endpoint};
use crate::util::*;
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::body::{Frame, Incoming};
use hyper::header::HeaderValue;
use hyper::{Method, Request, Response, StatusCode};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;

/// A response body: one buffer, or a stream of Server-Sent Events.
pub enum Body {
    Full(Option<Bytes>),
    Chan(mpsc::Receiver<Bytes>),
}

impl hyper::body::Body for Body {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match self.get_mut() {
            Body::Full(b) => Poll::Ready(b.take().filter(|b| !b.is_empty()).map(|b| Ok(Frame::data(b)))),
            Body::Chan(rx) => rx.poll_recv(cx).map(|o| o.map(|b| Ok(Frame::data(b)))),
        }
    }
    fn size_hint(&self) -> hyper::body::SizeHint {
        match self {
            Body::Full(Some(b)) => hyper::body::SizeHint::with_exact(b.len() as u64),
            Body::Full(None) => hyper::body::SizeHint::with_exact(0),
            Body::Chan(_) => hyper::body::SizeHint::default(),
        }
    }
    fn is_end_stream(&self) -> bool {
        matches!(self, Body::Full(None))
    }
}

type Resp = Response<Body>;

fn reply(status: u16, ctype: &'static str, body: impl Into<Bytes>) -> Resp {
    let mut r = Response::new(Body::Full(Some(body.into())));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    r.headers_mut().insert("content-type", HeaderValue::from_static(ctype));
    r
}

fn json(status: u16, body: String) -> Resp {
    reply(status, "application/json", body)
}

fn rpc_error(id: &str, e: &RpcErr) -> String {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{}}}", e.object())
}

fn rpc_result(id: &str, result: &str) -> String {
    let mut s = String::with_capacity(result.len() + id.len() + 40);
    s.push_str("{\"jsonrpc\":\"2.0\",\"id\":");
    s.push_str(id);
    s.push_str(",\"result\":");
    s.push_str(result);
    s.push('}');
    s
}

fn sse_event(data: &str) -> Bytes {
    let mut s = String::with_capacity(data.len() + 32);
    s.push_str("event: message\ndata: ");
    s.push_str(data);
    s.push_str("\n\n");
    Bytes::from(s)
}

fn sse_response(rx: mpsc::Receiver<Bytes>) -> Resp {
    let mut r = Response::new(Body::Chan(rx));
    let h = r.headers_mut();
    h.insert("content-type", HeaderValue::from_static("text/event-stream"));
    h.insert("cache-control", HeaderValue::from_static("no-cache"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

/// 401. An OAuth endpoint names its Protected Resource Metadata (RFC 9728, section 5.1), so
/// a client can find the authorization server. `error`: the error code of RFC 6750.
fn unauthorized(meta: Option<&str>, error: Option<&str>) -> Resp {
    let mut r = json(401, "{\"error\":\"unauthorized\"}".into());
    let mut v = String::from("Bearer");
    let mut parts = Vec::new();
    if let Some(e) = error {
        parts.push(format!("error=\"{e}\""));
    }
    if let Some(m) = meta {
        parts.push(format!("resource_metadata=\"{m}\""));
    }
    if !parts.is_empty() {
        v.push(' ');
        v.push_str(&parts.join(", "));
    }
    r.headers_mut().insert("www-authenticate", HeaderValue::from_str(&v).unwrap_or(HeaderValue::from_static("Bearer")));
    r
}

fn bearer(req: &Request<Incoming>) -> Option<&str> {
    req.headers().get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
}

/// Check the JWT of a request to an endpoint with `auth = "jwt"`.
/// `Ok`: the moment when the token expires. A stream ends then.
async fn authorize_jwt(app: &App, ep: &Endpoint, req: &Request<Incoming>, path_token: Option<&str>) -> Result<tokio::time::Instant, Resp> {
    let o = ep.cfg.oauth.as_ref().expect("an OAuth endpoint");
    let meta = prm_url(o, &ep.name);
    // A token in the URL is never accepted here.
    let (None, Some(token)) = (path_token, bearer(req)) else { return Err(unauthorized(Some(&meta), None)) };
    let checked = if o.local { crate::authz::verify(app, o, token) } else { crate::jwt::verify(o, token).await };
    match checked {
        Ok(exp) => {
            let left = exp.saturating_sub(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
            Ok(tokio::time::Instant::now() + Duration::from_secs(left))
        }
        Err(crate::jwt::Refusal::Invalid) => Err(unauthorized(Some(&meta), Some("invalid_token"))),
        Err(crate::jwt::Refusal::Scope) => {
            let mut r = json(403, "{\"error\":\"insufficient_scope\"}".into());
            let v = format!("Bearer error=\"insufficient_scope\", scope=\"{}\", resource_metadata=\"{meta}\"", o.scopes.join(" "));
            r.headers_mut().insert("www-authenticate", HeaderValue::from_str(&v).unwrap_or(HeaderValue::from_static("Bearer")));
            Err(r)
        }
    }
}

/// The path of the Protected Resource Metadata of an endpoint (RFC 9728, section 3.1).
const PRM_PREFIX: &str = "/.well-known/oauth-protected-resource/mcp/";

fn prm_url(o: &crate::config::OAuthCfg, name: &str) -> String {
    let base = o.resource.strip_suffix(&format!("/mcp/{name}")).unwrap_or(&o.resource);
    format!("{base}{PRM_PREFIX}{name}")
}

/// The Protected Resource Metadata of an OAuth endpoint. Other names get 404: an endpoint
/// with a static token does not show that it exists.
fn protected_resource(app: &App, name: &str) -> Resp {
    let state = app.state();
    let Some(o) = state.endpoints.get(name).and_then(|e| e.cfg.oauth.as_ref()) else { return reply(404, "text/plain", "not found\n") };
    let scopes = o.scopes.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",");
    let scopes = if o.scopes.is_empty() { String::new() } else { format!(",\"scopes_supported\":[{scopes}]") };
    let mut r = json(200, format!("{{\"resource\":{},\"authorization_servers\":[{}],\"bearer_methods_supported\":[\"header\"]{scopes}}}", json_str(&o.resource), json_str(&o.issuer)));
    r.headers_mut().insert("access-control-allow-origin", HeaderValue::from_static("*"));
    r.headers_mut().insert("cache-control", HeaderValue::from_static("max-age=300"));
    r
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(h, _)| h);
    matches!(h, "localhost" | "127.0.0.1" | "[::1]")
}

/// Find the endpoint and check the token. `None` means "refuse", with no detail.
fn authorize(app: &App, req: &Request<Incoming>, name: &str, path_token: Option<&str>) -> Option<Arc<Endpoint>> {
    let state = app.state();
    let ep = state.endpoints.get(name);
    let bearer = bearer(req);
    // A path below the endpoint is a token, and only an endpoint with `url_token` reads it.
    // On other endpoints there is nothing below the name.
    if path_token.is_some() && !ep.is_some_and(|e| e.cfg.url_token) {
        let _ = ct_eq(&sha256(b""), &[0u8; 32]);
        return None;
    }
    let token = path_token.or(bearer);
    // An OAuth endpoint is checked in `authorize_jwt`, never here.
    if ep.is_some_and(|e| e.cfg.oauth.is_some()) {
        let _ = token;
        return None;
    }
    match ep.map(|e| e.cfg.token_hash) {
        // An endpoint with no token is permitted only on a loopback address, and the Host
        // header must be a loopback name: a web page cannot reach it through DNS rebinding.
        Some(None) => {
            let host = req.headers().get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
            (path_token.is_none() && is_loopback_host(host)).then(|| ep.unwrap().clone())
        }
        hash => {
            // The work is the same for a wrong name and for a wrong token.
            let given = sha256(token.unwrap_or("").as_bytes());
            let want = hash.flatten().unwrap_or([0u8; 32]);
            (ct_eq(&given, &want) && hash.is_some() && token.is_some()).then(|| ep.unwrap().clone())
        }
    }
}

fn origin_ok(app: &App, req: &Request<Incoming>) -> bool {
    let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) else { return true };
    let state = app.state();
    if state.cfg.allowed_origins.iter().any(|o| o == origin || o == "*") {
        return true;
    }
    let host = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")).unwrap_or("");
    state.cfg.listen.ip().is_loopback() && is_loopback_host(host)
}

pub async fn route(app: Arc<App>, req: Request<Incoming>) -> Result<Resp, Infallible> {
    let path = req.uri().path();
    if crate::authz::is_path(path) {
        return Ok(crate::authz::handle(&app, req).await);
    }
    if let Some(name) = path.strip_prefix(PRM_PREFIX) {
        return Ok(match *req.method() {
            Method::GET | Method::HEAD => protected_resource(&app, name),
            _ => reply(405, "text/plain", ""),
        });
    }
    let Some(rest) = path.strip_prefix("/mcp/") else {
        return Ok(if path == "/healthz" { reply(200, "text/plain", "ok\n") } else { reply(404, "text/plain", "not found\n") });
    };
    let (name, path_token) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    // HTTP/1.1 permits one Host header. With two, a check could read one and a proxy the other.
    if req.headers().get_all("host").iter().count() > 1 {
        return Ok(reply(400, "text/plain", "more than one Host header\n"));
    }
    if !origin_ok(&app, &req) {
        return Ok(json(403, "{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32600,\"message\":\"this Origin is not permitted\"}}".into()));
    }
    let oauth_ep = app.state().endpoints.get(name).filter(|e| e.cfg.oauth.is_some()).cloned();
    let (ep, until) = match oauth_ep {
        Some(ep) => match authorize_jwt(&app, &ep, &req, path_token).await {
            Ok(until) => (ep, Some(until)),
            Err(r) => return Ok(r),
        },
        None => match authorize(&app, &req, name, path_token) {
            Some(ep) => (ep, None),
            None => return Ok(unauthorized(None, None)),
        },
    };
    Ok(match *req.method() {
        Method::POST => post(app, ep, req, until).await,
        // The stream of the legacy era for server-to-client messages.
        Method::GET if req.headers().get("accept").and_then(|v| v.to_str().ok()).is_some_and(|a| a.contains("text/event-stream")) => listen(app, ep, None, Filter { tools: true, prompts: true, resources: true }, until),
        _ => {
            let mut r = reply(405, "text/plain", "");
            r.headers_mut().insert("allow", HeaderValue::from_static("POST, GET"));
            r
        }
    })
}

#[derive(Clone, Copy, Default)]
struct Filter {
    tools: bool,
    prompts: bool,
    resources: bool,
}

/// The checks that the 2026-07-28 revision requires: the headers must say the same as the body.
fn check_modern(req_headers: &hyper::HeaderMap, method: &str, params: Option<&str>) -> Rpc<()> {
    let mismatch = |m: String| RpcErr::new(-32020, format!("Header mismatch: {m}")).http(400);
    let hmethod = req_headers.get("mcp-method").and_then(|v| v.to_str().ok()).ok_or_else(|| mismatch("the Mcp-Method header is missing".into()))?;
    if hmethod != method {
        return Err(mismatch(format!("Mcp-Method header value '{hmethod}' does not match body value '{method}'")));
    }
    let f = params.and_then(fields);
    let version = f.as_ref().and_then(|f| f.get("_meta")).and_then(fields).and_then(|m| m.get_str(META_VERSION));
    match version.as_deref() {
        Some(MODERN) => {}
        Some(v) => return Err(mismatch(format!("MCP-Protocol-Version header value '{MODERN}' does not match body value '{v}'"))),
        None => return Err(RpcErr::invalid_params(format!("the request has no _meta[\"{META_VERSION}\"]")).http(400)),
    }
    let key = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return Ok(()),
    };
    let body = f.and_then(|f| f.get_str(key)).unwrap_or_default();
    let header = req_headers.get("mcp-name").and_then(|v| v.to_str().ok()).ok_or_else(|| mismatch("the Mcp-Name header is missing".into()))?;
    let decoded = header_decode(header).ok_or_else(|| mismatch("the Mcp-Name header is not valid".into()))?;
    if decoded != body {
        return Err(mismatch(format!("Mcp-Name header value '{decoded}' does not match body value '{body}'")));
    }
    Ok(())
}

async fn post(app: Arc<App>, ep: Arc<Endpoint>, req: Request<Incoming>, until: Option<tokio::time::Instant>) -> Resp {
    let max = app.state().cfg.max_body;
    let (parts, body) = req.into_parts();
    let body = match Limited::new(body, max).collect().await {
        Ok(b) => b.to_bytes(),
        Err(_) => return json(413, format!("{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":-32600,\"message\":\"the request is larger than {max} bytes\"}}}}")),
    };
    let Ok(text) = std::str::from_utf8(&body) else { return json(400, "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32700,\"message\":\"Parse error\"}}".into()) };
    let Some(m) = parse_msg(text) else {
        let batch = text.trim_start().starts_with('[');
        return json(400, format!("{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":{},\"message\":\"{}\"}}}}", if batch { -32600 } else { -32700 }, if batch { "JSON-RPC batches are not supported" } else { "Parse error" }));
    };
    let (Some(method), Some(id)) = (m.method.as_deref(), m.id) else {
        // A notification or a response: there is nothing to answer.
        let mut r = Response::new(Body::Full(None));
        *r.status_mut() = StatusCode::ACCEPTED;
        return r;
    };
    let id = id.get();
    let params = m.params.map(|p| p.get());
    let modern = match parts.headers.get("mcp-protocol-version").and_then(|v| v.to_str().ok()) {
        Some(MODERN) => true,
        None => false,
        Some(v) if LEGACY.contains(&v) => false,
        Some(v) => {
            let supported = std::iter::once(MODERN).chain(LEGACY.iter().copied()).map(|v| format!("\"{v}\"")).collect::<Vec<_>>().join(",");
            let e = RpcErr::new(-32022, "Unsupported protocol version").data(format!("{{\"supported\":[{supported}],\"requested\":{}}}", json_str(v)));
            return json(400, rpc_error(id, &e));
        }
    };
    if modern {
        if let Err(e) = check_modern(&parts.headers, method, params) {
            return json(e.http, rpc_error(id, &e));
        }
        if method == "subscriptions/listen" {
            #[derive(serde::Deserialize, Default)]
            struct N {
                #[serde(default, rename = "toolsListChanged")]
                tools: bool,
                #[serde(default, rename = "promptsListChanged")]
                prompts: bool,
                #[serde(default, rename = "resourcesListChanged")]
                resources: bool,
            }
            let n: N = params.and_then(fields).and_then(|f| f.get("notifications")).and_then(|n| serde_json::from_str(n).ok()).unwrap_or_default();
            return listen(app, ep, Some(id.to_string()), Filter { tools: n.tools, prompts: n.prompts, resources: n.resources }, until);
        }
    } else if params.is_some_and(|p| p.contains(META_VERSION)) && params.and_then(fields).and_then(|f| f.get("_meta")).and_then(fields).is_some_and(|m| m.get(META_VERSION).is_some()) {
        let e = RpcErr::new(-32020, "Header mismatch: the body names a protocol version and the MCP-Protocol-Version header is missing");
        return json(400, rpc_error(id, &e));
    }
    // Only these methods can send progress before the answer.
    if !matches!(method, "tools/call" | "prompts/get" | "resources/read" | "completion/complete") {
        return match gateway::handle(&ep, modern, method, params, None).await {
            Ok(r) => json(200, rpc_result(id, &r)),
            Err(e) => json(e.http, rpc_error(id, &e)),
        };
    }
    let id = id.to_string();
    let method = method.to_string();
    let params = params.map(|p| body.slice_ref(p.as_bytes()));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let mut fut = Box::pin(async move {
        // The bytes were valid UTF-8 a moment ago; this is a slice of them.
        let p = params.as_ref().map(|b| unsafe { std::str::from_utf8_unchecked(b) });
        gateway::handle(&ep, modern, &method, p, Some(&tx)).await
    });
    let first = tokio::select! {
        biased;
        r = &mut fut => return match r {
            Ok(r) => json(200, rpc_result(&id, &r)),
            Err(e) => json(e.http, rpc_error(&id, &e)),
        },
        Some(n) = rx.recv() => n,
    };
    // The origin reports progress: answer with a stream, and end it with the result.
    let (btx, brx) = mpsc::channel::<Bytes>(64);
    let _ = btx.try_send(sse_event(&first));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                // The client closed the stream: dropping the call cancels it at the origin.
                _ = btx.closed() => return,
                Some(n) = rx.recv() => {
                    if btx.send(sse_event(&n)).await.is_err() {
                        return;
                    }
                }
                r = &mut fut => {
                    while let Ok(n) = rx.try_recv() {
                        let _ = btx.send(sse_event(&n)).await;
                    }
                    let last = match r {
                        Ok(r) => rpc_result(&id, &r),
                        Err(e) => rpc_error(&id, &e),
                    };
                    let _ = btx.send(sse_event(&last)).await;
                    return;
                }
            }
        }
    });
    sse_response(brx)
}

/// A long stream that tells the client when the lists of the endpoint change.
/// `sub` is the request id of a modern `subscriptions/listen`; `None` is the legacy GET stream.
/// `until`: the moment when the JWT of the request expires. The stream ends then, and the
/// client must open it again with a new token.
fn listen(app: Arc<App>, ep: Arc<Endpoint>, sub: Option<String>, filter: Filter, until: Option<tokio::time::Instant>) -> Resp {
    let (tx, rx) = mpsc::channel::<Bytes>(16);
    let mut changes = app.changes.subscribe();
    tokio::spawn(async move {
        let meta = sub.as_ref().map(|id| format!("\"_meta\":{{\"io.modelcontextprotocol/subscriptionId\":{id}}}"));
        if let Some(meta) = &meta {
            let ack = format!(
                "{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/subscriptions/acknowledged\",\"params\":{{{meta},\"notifications\":{{\"toolsListChanged\":{},\"promptsListChanged\":{},\"resourcesListChanged\":{}}}}}}}",
                filter.tools, filter.prompts, filter.resources
            );
            if tx.send(sse_event(&ack)).await.is_err() {
                return;
            }
        }
        let end = async |tx: &mpsc::Sender<Bytes>| {
            if let Some(meta) = &meta {
                let id = sub.as_deref().unwrap_or("null");
                let _ = tx.send(sse_event(&format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"resultType\":\"complete\",{meta}}}}}"))).await;
            }
        };
        let expiry = async {
            match until {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(expiry);
        let mut alive = tokio::time::interval(Duration::from_secs(25));
        alive.tick().await;
        loop {
            let name = tokio::select! {
                _ = tx.closed() => return,
                _ = &mut expiry => {
                    end(&tx).await;
                    return;
                }
                _ = alive.tick() => {
                    if tx.send(Bytes::from_static(b": keep-alive\n\n")).await.is_err() {
                        return;
                    }
                    continue;
                }
                c = changes.recv() => match c {
                    Ok(n) => n,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => "*".into(),
                    Err(_) => return,
                },
            };
            // The stream ends when the endpoint goes away or gets a new token.
            let state = app.state();
            let Some(now) = state.endpoints.get(&ep.name).filter(|e| e.cfg.token_hash == ep.cfg.token_hash && e.cfg.oauth == ep.cfg.oauth) else {
                end(&tx).await;
                return;
            };
            let mine = &*name == "*" || name.strip_prefix('@').is_some_and(|e| e == ep.name) || now.cfg.servers.iter().any(|s| s.as_str() == &*name);
            if !mine {
                continue;
            }
            for (on, kind) in [(filter.tools, "tools"), (filter.prompts && now.cfg.prompts, "prompts"), (filter.resources && now.cfg.resources, "resources")] {
                if !on {
                    continue;
                }
                let params = meta.as_ref().map(|m| format!(",\"params\":{{{m}}}")).unwrap_or_default();
                if tx.send(sse_event(&format!("{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/{kind}/list_changed\"{params}}}"))).await.is_err() {
                    return;
                }
            }
        }
    });
    sse_response(rx)
}

fn serve_conn(app: Arc<App>, stream: tokio::net::TcpStream) {
    tokio::spawn(async move {
        let mut http = hyper::server::conn::http1::Builder::new();
        http.timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(Duration::from_secs(15)).keep_alive(true);
        let svc = hyper::service::service_fn(move |req| route(app.clone(), req));
        let _ = http.serve_connection(hyper_util::rt::TokioIo::new(stream), svc).await;
    });
}

/// Accept connections. With more than one worker, each extra worker is a thread with its
/// own single-threaded runtime, and a connection stays on one thread for its whole life:
/// no locks and no wake-ups between threads on the request path.
pub async fn serve(app: Arc<App>, listener: tokio::net::TcpListener, workers: usize) {
    let mut others = Vec::new();
    for i in 1..workers {
        let (tx, mut rx) = mpsc::unbounded_channel::<std::net::TcpStream>();
        let app = app.clone();
        let spawned = std::thread::Builder::new().name(format!("worker-{i}")).spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            rt.block_on(async move {
                while let Some(s) = rx.recv().await {
                    if let Ok(s) = tokio::net::TcpStream::from_std(s) {
                        serve_conn(app.clone(), s);
                    }
                }
            });
        });
        if spawned.is_ok() {
            others.push(tx);
        }
    }
    let mut turn = 0usize;
    loop {
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                crate::debug!("accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        turn = (turn + 1) % (others.len() + 1);
        if turn == 0 {
            serve_conn(app.clone(), stream);
        } else if let Ok(s) = stream.into_std() {
            let _ = others[turn - 1].send(s);
        }
    }
}

/// Serve one endpoint on stdin and stdout, for a client that can only start a process.
pub async fn stdio(ep: Arc<Endpoint>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            // A result of a remote server can contain line breaks between tokens.
            let mut line = one_line(line);
            line.push('\n');
            if out.write_all(line.as_bytes()).await.is_err() || out.flush().await.is_err() {
                return;
            }
        }
    });
    while let Ok(Some(line)) = lines.next_line().await {
        let (ep, out) = (ep.clone(), out_tx.clone());
        tokio::spawn(async move {
            let Some(m) = parse_msg(&line) else {
                let _ = out.send("{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32700,\"message\":\"Parse error\"}}".into());
                return;
            };
            let (Some(method), Some(id)) = (m.method.as_deref(), m.id) else { return };
            let params = m.params.map(|p| p.get());
            let modern = params.and_then(fields).and_then(|f| f.get("_meta")).and_then(fields).is_some_and(|f| f.get(META_VERSION).is_some());
            // Progress notifications go to the same output.
            let r = gateway::handle(&ep, modern, method, params, Some(&out)).await;
            let _ = out.send(match r {
                Ok(r) => rpc_result(id.get(), &r),
                Err(e) => rpc_error(id.get(), &e),
            });
        });
    }
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
}
