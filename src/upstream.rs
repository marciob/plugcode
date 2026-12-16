//! Connections to the origin MCP servers: local (stdio) and remote (Streamable HTTP).
//!
//! One origin server has at most one connection, and all clients share it. The gateway
//! speaks both protocol eras to an origin: "modern" (2026-07-28, no handshake) and
//! "legacy" (the `initialize` handshake of 2025-11-25 and earlier).

use crate::config::{Kind, Proto, ServerCfg};
use crate::util::*;
use crate::{debug, log};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{HeaderName, HeaderValue};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

/// Notifications that belong to one client request go into a sink, as JSON-RPC text.
pub type Sink = mpsc::UnboundedSender<String>;

/// An internal code: the connection is gone, connect again and try one more time.
const RETRY: i64 = i64::MIN;
/// An internal code: the server does not have the Streamable HTTP transport.
const OLD_TRANSPORT: i64 = i64::MIN + 1;

fn gone(msg: impl Into<String>) -> RpcErr {
    RpcErr::new(RETRY, msg)
}

#[derive(Clone, Debug)]
pub struct Info {
    pub modern: bool,
    /// The protocol version that the gateway uses with this origin.
    pub version: String,
    /// The `capabilities` object of the origin, as JSON text.
    pub caps: String,
    pub instructions: Option<String>,
}

impl Info {
    pub fn has(&self, cap: &str) -> bool {
        fields(&self.caps).map(|f| f.get(cap).is_some()).unwrap_or(false)
    }
    fn list_changed(&self, cap: &str) -> bool {
        #[derive(Deserialize)]
        struct C {
            #[serde(default, rename = "listChanged")]
            list_changed: bool,
        }
        fields(&self.caps).and_then(|f| f.get(cap)).and_then(|c| serde_json::from_str::<C>(c).ok()).map(|c| c.list_changed).unwrap_or(false)
    }
}

/// The JSON for `_meta` that a modern request needs.
fn modern_meta() -> String {
    format!("\"{META_VERSION}\":\"{MODERN}\",\"io.modelcontextprotocol/clientInfo\":{{\"name\":\"plugcode\",\"version\":\"{VERSION}\"}},\"io.modelcontextprotocol/clientCapabilities\":{{}}")
}

/// Make sure that `params` holds the per-request metadata of the modern era.
fn with_modern_meta(params: Option<&str>) -> String {
    let Some(p) = params else { return format!("{{\"_meta\":{{{}}}}}", modern_meta()) };
    let Some(f) = fields(p) else { return p.to_string() };
    match f.get("_meta").and_then(fields) {
        Some(m) if m.get(META_VERSION).is_some() => p.to_string(),
        Some(m) if !m.0.is_empty() => {
            let inner = m.write(&[]);
            let meta = format!("{},{}}}", &inner[..inner.len() - 1], modern_meta());
            f.write(&[("_meta", Some(&meta))])
        }
        _ => f.write(&[("_meta", Some(&format!("{{{}}}", modern_meta())))]),
    }
}

const META_PREFIX: &str = "io.modelcontextprotocol/";

/// Remove the per-request metadata of the modern era. A legacy server does not know it,
/// and some legacy servers refuse a request that has it.
fn without_modern_meta(params: &str) -> String {
    let Some(f) = fields(params) else { return params.to_string() };
    let Some(m) = f.get("_meta").and_then(fields) else { return params.to_string() };
    let drop: Vec<(&str, Option<&str>)> = m.0.iter().filter(|(k, _)| k.starts_with(META_PREFIX)).map(|(k, _)| (k.as_str(), None)).collect();
    if drop.is_empty() {
        return params.to_string();
    }
    if drop.len() == m.0.len() {
        return f.write(&[("_meta", None)]);
    }
    f.write(&[("_meta", Some(&m.write(&drop)))])
}

// ───────────────────────────── stdio ─────────────────────────────

enum Up {
    Notif(String),
    Done(Rpc<String>),
}

struct Pending {
    tx: mpsc::UnboundedSender<Up>,
    /// The progress token of the client, as JSON text. The origin sees the request number.
    token: Option<String>,
}

/// How a message goes to an origin that answers on one shared channel.
enum Out {
    /// A local process: one line on its stdin.
    Stdin(tokio::sync::Mutex<tokio::process::ChildStdin>),
    /// The old HTTP+SSE transport (2024-11-05): one POST for each message. The answers
    /// come on a long GET stream.
    Post { uri: hyper::Uri, headers: Vec<(HeaderName, HeaderValue)> },
}

/// A connection where all answers come on one shared channel: a local process, or a
/// remote server with the old HTTP+SSE transport.
pub struct StdioConn {
    out: Out,
    /// Stops the task that reads the GET stream of an HTTP+SSE server.
    reader: Mutex<Option<tokio::task::AbortHandle>>,
    pending: Mutex<HashMap<u64, Pending>>,
    next: AtomicU64,
    alive: AtomicBool,
    pid: u32,
    info: OnceLock<Info>,
}

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// True while a process of the group is there.
pub fn group_alive(pgid: u32) -> bool {
    pgid > 1 && unsafe { kill(-(pgid as i32), 0) } == 0
}

/// End all processes of the group now.
pub fn group_kill(pgid: u32) {
    if pgid > 1 {
        unsafe {
            kill(-(pgid as i32), 9);
        }
    }
}

/// The environment variables that a local server always receives.
const SAFE_ENV: &[&str] = &["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "SHELL", "TZ"];

impl StdioConn {
    async fn write(&self, line: String) -> Rpc<()> {
        match &self.out {
            Out::Stdin(stdin) => {
                // One line is one message. The parameters of a client are copied as text,
                // and they can contain line breaks.
                let mut line = one_line(line);
                line.push('\n');
                let mut w = stdin.lock().await;
                let r = async {
                    w.write_all(line.as_bytes()).await?;
                    w.flush().await
                }
                .await;
                if r.is_err() {
                    self.alive.store(false, Ordering::Relaxed);
                    return Err(gone("the server process closed its input"));
                }
            }
            Out::Post { uri, headers } => {
                let mut req = hyper::Request::post(uri.clone()).header("content-type", "application/json").body(Full::new(Bytes::from(line.trim_end().to_string()))).map_err(|e| RpcErr::internal(e.to_string()))?;
                for (k, v) in headers {
                    req.headers_mut().insert(k.clone(), v.clone());
                }
                match http_client().request(req).await {
                    Ok(r) if r.status().is_success() => {}
                    Ok(r) => {
                        self.stop();
                        return Err(gone(format!("the server answered HTTP {} to a message", r.status().as_u16())));
                    }
                    Err(e) => {
                        self.stop();
                        return Err(gone(format!("cannot reach the server: {e}")));
                    }
                }
            }
        }
        Ok(())
    }

    /// Stop the connection: the process group of a local server, or the stream of a
    /// remote one. The open requests fail.
    fn stop(&self) {
        if !self.alive.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Some(r) = self.reader.lock().unwrap().take() {
            r.abort();
            self.pending.lock().unwrap().clear();
        }
        // A process id of 0 would mean "the process group of the gateway". Never signal it.
        if self.pid > 1 {
            let pid = self.pid as i32;
            unsafe {
                kill(-pid, 15);
            }
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                unsafe {
                    kill(-pid, 9);
                }
            });
        }
    }

    async fn request(self: &Arc<Self>, method: &str, params: Option<&str>, sink: Option<&Sink>, timeout: Duration) -> Rpc<String> {
        if !self.alive.load(Ordering::Relaxed) {
            return Err(gone("the server process stopped"));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::unbounded_channel();
        // The origin connection is shared, so two clients can use the same progress token.
        // The origin gets the request number as the token; the answer path puts the
        // token of the client back.
        let mut token = None;
        let mut rewritten = None;
        if sink.is_some()
            && let Some(p) = params
            && p.contains("progressToken")
            && let Some(f) = fields(p)
            && let Some(m) = f.get("_meta").and_then(fields)
            && let Some(t) = m.get("progressToken")
        {
            token = Some(t.to_string());
            let meta = m.write(&[("progressToken", Some(&id.to_string()))]);
            rewritten = Some(f.write(&[("_meta", Some(&meta))]));
        }
        let params = rewritten.as_deref().or(params);
        let mut line = String::with_capacity(params.map_or(0, str::len) + method.len() + 64);
        line.push_str("{\"jsonrpc\":\"2.0\",\"id\":");
        line.push_str(&id.to_string());
        line.push_str(",\"method\":");
        line.push_str(&json_str(method));
        if let Some(p) = params {
            line.push_str(",\"params\":");
            line.push_str(p);
        }
        line.push_str("}\n");
        self.pending.lock().unwrap().insert(id, Pending { tx, token });
        let mut guard = Cancel { conn: self, id, armed: true };
        self.write(line).await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(Up::Notif(n))) => {
                    if let Some(s) = sink {
                        let _ = s.send(n);
                    }
                }
                Ok(Some(Up::Done(r))) => {
                    guard.armed = false;
                    return r;
                }
                Ok(None) => {
                    guard.armed = false;
                    return Err(RpcErr::internal("the server process stopped before it answered"));
                }
                Err(_) => {
                    // A legacy server must not get a cancel notification before `initialize`.
                    if method == "server/discover" {
                        guard.armed = false;
                        self.pending.lock().unwrap().remove(&id);
                    }
                    return Err(RpcErr::internal(format!("no answer from the server in {} s", timeout.as_secs())));
                }
            }
        }
    }

    /// Handle one line from the origin.
    fn on_line(self: &Arc<Self>, line: &str, server: &Server) {
        let Some(m) = parse_msg(line) else {
            debug!("{}: a line on stdout is not JSON-RPC: {:.120}", server.name, line);
            return;
        };
        match (&m.method, m.id) {
            (Some(method), Some(id)) => {
                // A request from the origin. The gateway declares no client capabilities,
                // so only `ping` is expected.
                let reply = if method == "ping" {
                    format!("{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{}}}}\n", id.get())
                } else {
                    format!("{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":-32601,\"message\":\"plugcode does not relay {}\"}}}}\n", id.get(), method.replace(['"', '\\'], ""))
                };
                let c = self.clone();
                tokio::spawn(async move {
                    let _ = c.write(reply).await;
                });
            }
            (Some(method), None) => match &**method {
                "notifications/progress" => {
                    let Some(f) = m.params.and_then(|p| fields(p.get())) else { return };
                    let Some(n) = f.get("progressToken").and_then(|t| t.parse::<u64>().ok()) else { return };
                    let p = self.pending.lock().unwrap();
                    if let Some(Pending { tx, token: Some(token) }) = p.get(&n) {
                        let params = f.write(&[("progressToken", Some(token))]);
                        let _ = tx.send(Up::Notif(format!("{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{params}}}")));
                    }
                }
                "notifications/tools/list_changed" | "notifications/prompts/list_changed" | "notifications/resources/list_changed" => server.invalidate(),
                _ => {}
            },
            (None, Some(id)) => {
                let Ok(n) = id.get().parse::<u64>() else { return };
                let Some(p) = self.pending.lock().unwrap().remove(&n) else { return };
                let r = match (m.result, m.error) {
                    (Some(r), _) => Ok(r.get().to_string()),
                    (None, Some(e)) => Err(RpcErr::raw(e.get())),
                    _ => Err(RpcErr::internal("the server sent an answer with no result")),
                };
                let _ = p.tx.send(Up::Done(r));
            }
            _ => {}
        }
    }
}

/// When a client goes away before the answer, tell the origin to stop the work.
struct Cancel<'a> {
    conn: &'a Arc<StdioConn>,
    id: u64,
    armed: bool,
}

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.conn.pending.lock().unwrap().remove(&self.id);
        if self.conn.alive.load(Ordering::Relaxed) {
            let (c, id) = (self.conn.clone(), self.id);
            tokio::spawn(async move {
                let _ = c.write(format!("{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{{\"requestId\":{id},\"reason\":\"the client went away\"}}}}\n")).await;
            });
        }
    }
}

impl Drop for StdioConn {
    fn drop(&mut self) {
        if self.alive.load(Ordering::Relaxed) && self.pid > 1 {
            unsafe {
                kill(-(self.pid as i32), 15);
            }
        }
    }
}

// ───────────────────────────── HTTP ─────────────────────────────

type HttpClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>;

/// Each worker thread has its own connection pool, so a call never moves between threads.
/// The TLS settings (the root certificates) are built once and shared.
pub(crate) fn http_client() -> HttpClient {
    use hyper_rustls::ConfigBuilderExt;
    static TLS: OnceLock<rustls::ClientConfig> = OnceLock::new();
    thread_local! {
        static CLIENT: HttpClient = {
            let mut http = HttpConnector::new();
            http.set_nodelay(true);
            http.enforce_http(false);
            http.set_connect_timeout(Some(Duration::from_secs(15)));
            let tls = TLS.get_or_init(|| rustls::ClientConfig::builder().with_webpki_roots().with_no_client_auth()).clone();
            let https = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls).https_or_http().enable_http1().wrap_connector(http);
            Client::builder(hyper_util::rt::TokioExecutor::new()).pool_idle_timeout(Duration::from_secs(90)).build(https)
        };
    }
    CLIENT.with(|c| c.clone())
}

pub struct HttpConn {
    uri: hyper::Uri,
    headers: Vec<(HeaderName, HeaderValue)>,
    session: RwLock<Option<HeaderValue>>,
    alive: AtomicBool,
    next: AtomicU64,
    info: OnceLock<Info>,
}

/// Read the events of a Server-Sent Events body, one JSON-RPC message per event.
struct Sse {
    buf: Vec<u8>,
}

impl Sse {
    /// Take the next complete event out of the buffer and return its data.
    fn next(&mut self) -> Option<String> {
        self.next_event().map(|(_, data)| data)
    }

    /// The next complete event: (event name, data).
    fn next_event(&mut self) -> Option<(String, String)> {
        loop {
            let (end, skip) = (0..self.buf.len()).find_map(|i| {
                if self.buf[i..].starts_with(b"\n\n") {
                    Some((i, 2))
                } else if self.buf[i..].starts_with(b"\r\n\r\n") {
                    Some((i, 4))
                } else {
                    None
                }
            })?;
            let ev: Vec<u8> = self.buf.drain(..end + skip).collect();
            let (mut name, mut data) = (String::new(), String::new());
            for line in String::from_utf8_lossy(&ev[..end]).lines() {
                if let Some(d) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(d.strip_prefix(' ').unwrap_or(d));
                } else if let Some(n) = line.strip_prefix("event:") {
                    name = n.trim().to_string();
                }
            }
            if !data.is_empty() {
                return Some((name, data));
            }
        }
    }
}

struct HttpReply {
    status: u16,
    session: Option<HeaderValue>,
    /// `None`: the origin sent no JSON-RPC answer (for example 202 for a notification).
    rpc: Option<Rpc<String>>,
}

impl HttpConn {
    async fn post(&self, body: String, method: &str, name: Option<&str>, extra: &[(String, String)], version: Option<&str>, modern: bool, sink: Option<&Sink>) -> Rpc<HttpReply> {
        let mut req = hyper::Request::post(self.uri.clone()).header("content-type", "application/json").header("accept", "application/json, text/event-stream");
        if let Some(v) = version {
            req = req.header("mcp-protocol-version", v);
        }
        if modern {
            req = req.header("mcp-method", method);
            if let Some(n) = name {
                req = req.header("mcp-name", header_value(n));
            }
            for (k, v) in extra {
                req = req.header(format!("mcp-param-{k}"), header_value(v));
            }
        }
        if let Some(s) = self.session.read().unwrap().clone() {
            req = req.header("mcp-session-id", s);
        }
        let mut req = req.body(Full::new(Bytes::from(body))).map_err(|e| RpcErr::internal(format!("cannot build the request: {e}")))?;
        for (k, v) in &self.headers {
            req.headers_mut().insert(k.clone(), v.clone());
        }
        let resp = http_client().request(req).await.map_err(|e| RpcErr::internal(format!("cannot reach {}: {e}", self.uri.host().unwrap_or("the server"))))?;
        let status = resp.status().as_u16();
        let session = resp.headers().get("mcp-session-id").cloned();
        let is_sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/event-stream"));
        let mut body = resp.into_body();
        let answer = |text: &str| -> Option<Rpc<String>> {
            let m = parse_msg(text)?;
            match (m.result, m.error) {
                (Some(r), _) => Some(Ok(r.get().to_string())),
                (None, Some(e)) => Some(Err(RpcErr::raw(e.get()))),
                _ => None,
            }
        };
        if is_sse {
            let mut sse = Sse { buf: Vec::new() };
            while let Some(frame) = body.frame().await {
                let Ok(frame) = frame else { break };
                let Some(chunk) = frame.data_ref() else { continue };
                sse.buf.extend_from_slice(chunk);
                while let Some(data) = sse.next() {
                    if let Some(rpc) = answer(&data) {
                        return Ok(HttpReply { status, session, rpc: Some(rpc) });
                    }
                    // A notification for this request. A request from the origin is not relayed.
                    if let Some(s) = sink
                        && parse_msg(&data).is_some_and(|m| m.method.is_some() && m.id.is_none())
                    {
                        let _ = s.send(data);
                    }
                }
            }
            return Ok(HttpReply { status, session, rpc: Some(Err(RpcErr::internal("the server closed the stream before it answered"))) });
        }
        let bytes = body.collect().await.map(|b| b.to_bytes()).map_err(|e| RpcErr::internal(format!("the answer of the server broke off: {e}")))?;
        let rpc = std::str::from_utf8(&bytes).ok().and_then(answer);
        Ok(HttpReply { status, session, rpc })
    }

    async fn request(&self, method: &str, params: Option<&str>, name: Option<&str>, extra: &[(String, String)], sink: Option<&Sink>) -> Rpc<String> {
        let info = self.info.get().expect("connected");
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut body = String::with_capacity(params.map_or(0, str::len) + method.len() + 48);
        body.push_str("{\"jsonrpc\":\"2.0\",\"id\":");
        body.push_str(&id.to_string());
        body.push_str(",\"method\":");
        body.push_str(&json_str(method));
        if let Some(p) = params {
            body.push_str(",\"params\":");
            body.push_str(p);
        }
        body.push('}');
        let r = self.post(body, method, name, extra, Some(&info.version), info.modern, sink).await?;
        // A legacy server forgets a session when it restarts. It then answers 404 (the rule
        // of the specification), or 400 with a text about the session. The body can be a
        // JSON-RPC error or plain text. The gateway starts a new session and tries again.
        let had_session = !info.modern && self.session.read().unwrap().is_some();
        let lost = had_session
            && match (&r.rpc, r.status) {
                (_, 404) => true,
                (None, 400) => true,
                (Some(Err(e)), 400) => e.raw.as_deref().unwrap_or("").to_ascii_lowercase().contains("session"),
                _ => false,
            };
        if lost {
            self.alive.store(false, Ordering::Relaxed);
            return Err(gone("the session ended"));
        }
        match r.rpc {
            Some(rpc) => rpc,
            None => Err(RpcErr::internal(format!("the server answered HTTP {} without a JSON-RPC message", r.status))),
        }
    }
}

// ───────────────────────────── one origin server ─────────────────────────────

pub enum Conn {
    Stdio(Arc<StdioConn>),
    Http(HttpConn),
}

impl Conn {
    pub fn info(&self) -> &Info {
        match self {
            Conn::Stdio(c) => c.info.get().expect("connected"),
            Conn::Http(c) => c.info.get().expect("connected"),
        }
    }
    fn alive(&self) -> bool {
        match self {
            Conn::Stdio(c) => c.alive.load(Ordering::Relaxed),
            Conn::Http(c) => c.alive.load(Ordering::Relaxed),
        }
    }
    fn busy(&self) -> bool {
        match self {
            Conn::Stdio(c) => !c.pending.lock().unwrap().is_empty(),
            Conn::Http(_) => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub name: String,
    /// The tool definition, as JSON text, exactly as the origin sent it.
    pub raw: String,
    /// Arguments that a modern HTTP request mirrors into `Mcp-Param-*` headers.
    pub hdrs: Vec<(Vec<String>, String)>,
}

/// What an origin server offers.
#[derive(Debug)]
pub struct Lists {
    pub info: Info,
    pub tools: Vec<Tool>,
    /// (name, definition)
    pub prompts: Vec<(String, String)>,
    /// (uri, definition)
    pub resources: Vec<(String, String)>,
    /// (uriTemplate, definition)
    pub templates: Vec<(String, String)>,
    pub expires: Option<Instant>,
    from_disk: bool,
}

pub struct Server {
    pub name: String,
    pub cfg: ServerCfg,
    conn: RwLock<Option<Arc<Conn>>>,
    connecting: tokio::sync::Mutex<()>,
    lists: RwLock<Option<Arc<Lists>>>,
    listing: tokio::sync::Mutex<()>,
    stale: AtomicBool,
    /// Goes up each time the lists change. An endpoint view remembers the value it saw.
    pub generation: AtomicU64,
    last_used: AtomicU64,
    cache_file: Option<std::path::PathBuf>,
    /// Tells the endpoints that the lists of a server changed.
    changes: tokio::sync::broadcast::Sender<Arc<str>>,
    start: Instant,
}

#[derive(Deserialize)]
struct Page<'a> {
    #[serde(borrow, default)]
    tools: Vec<&'a RawValue>,
    #[serde(borrow, default)]
    prompts: Vec<&'a RawValue>,
    #[serde(borrow, default)]
    resources: Vec<&'a RawValue>,
    #[serde(borrow, default, rename = "resourceTemplates")]
    templates: Vec<&'a RawValue>,
    #[serde(default, rename = "nextCursor")]
    next: Option<String>,
    #[serde(default, rename = "ttlMs")]
    ttl_ms: Option<f64>,
}

#[derive(Deserialize)]
struct Named {
    #[serde(default)]
    name: String,
    #[serde(default)]
    uri: String,
    #[serde(default, rename = "uriTemplate")]
    uri_template: String,
    #[serde(default, rename = "inputSchema")]
    input_schema: Option<serde_json::Value>,
}

/// Find the `x-mcp-header` annotations that are reachable through `properties` only.
fn header_params(schema: &serde_json::Value, path: &mut Vec<String>, out: &mut Vec<(Vec<String>, String)>) {
    let Some(props) = schema.get("properties").and_then(|p| p.as_object()) else { return };
    for (k, v) in props {
        path.push(k.clone());
        if let Some(h) = v.get("x-mcp-header").and_then(|h| h.as_str()) {
            out.push((path.clone(), h.to_string()));
        }
        header_params(v, path, out);
        path.pop();
    }
}

fn parse_tool(raw: &str) -> Option<Tool> {
    let n: Named = serde_json::from_str(raw).ok()?;
    if n.name.is_empty() {
        return None;
    }
    let mut hdrs = Vec::new();
    if raw.contains("x-mcp-header")
        && let Some(s) = &n.input_schema
    {
        header_params(s, &mut Vec::new(), &mut hdrs);
    }
    Some(Tool { name: n.name, raw: raw.to_string(), hdrs })
}

/// The `Mcp-Param-*` headers for one call of `tool`.
pub fn param_headers(tool: &Tool, params: &str) -> Vec<(String, String)> {
    if tool.hdrs.is_empty() {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(params) else { return Vec::new() };
    let mut out = Vec::new();
    for (path, header) in &tool.hdrs {
        let mut cur = v.get("arguments");
        for p in path {
            cur = cur.and_then(|c| c.get(p));
        }
        match cur {
            Some(serde_json::Value::String(s)) => out.push((header.clone(), s.clone())),
            Some(serde_json::Value::Bool(b)) => out.push((header.clone(), b.to_string())),
            Some(serde_json::Value::Number(n)) => out.push((header.clone(), n.to_string())),
            _ => {}
        }
    }
    out
}

impl Server {
    pub fn new(name: &str, cfg: ServerCfg, cache_dir: Option<&std::path::Path>, changes: tokio::sync::broadcast::Sender<Arc<str>>) -> Arc<Server> {
        // The cache file name depends on the definition, so a changed definition starts clean.
        let cache_file = match &cfg.kind {
            Kind::Stdio { .. } => cache_dir.map(|d| d.join(format!("{name}-{}.json", &hex(&sha256(format!("{cfg:?}").as_bytes()))[..16]))),
            Kind::Http { .. } => None,
        };
        Arc::new(Server { name: name.to_string(), cfg, conn: RwLock::new(None), connecting: tokio::sync::Mutex::new(()), lists: RwLock::new(None), listing: tokio::sync::Mutex::new(()), stale: AtomicBool::new(false), generation: AtomicU64::new(0), last_used: AtomicU64::new(0), cache_file, changes, start: Instant::now() })
    }

    fn touch(&self) {
        self.last_used.store(self.start.elapsed().as_secs(), Ordering::Relaxed);
    }

    /// The origin said that its lists changed.
    fn invalidate(&self) {
        self.stale.store(true, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Relaxed);
        let _ = self.changes.send(self.name.as_str().into());
    }

    pub fn is_connected(&self) -> bool {
        self.conn.read().unwrap().as_ref().is_some_and(|c| c.alive())
    }

    /// Stop the connection. A later call starts it again.
    pub fn shutdown(&self) {
        if let Some(c) = self.conn.write().unwrap().take()
            && let Conn::Stdio(s) = &*c
        {
            s.stop();
        }
    }

    /// The process group of the local server, when it runs.
    pub fn group(&self) -> Option<u32> {
        match self.conn.read().unwrap().as_deref() {
            Some(Conn::Stdio(c)) if c.pid > 1 => Some(c.pid),
            _ => None,
        }
    }

    /// Stop a local server that had no call for `idle_stop` seconds.
    pub fn stop_if_idle(&self) {
        if self.cfg.idle_stop == 0 {
            return;
        }
        let idle = self.start.elapsed().as_secs().saturating_sub(self.last_used.load(Ordering::Relaxed));
        let quiet = self.conn.read().unwrap().as_ref().is_some_and(|c| matches!(**c, Conn::Stdio(_)) && c.alive() && !c.busy());
        if quiet && idle >= self.cfg.idle_stop {
            log!("{}: no call for {idle} s, the process stops", self.name);
            self.shutdown();
        }
    }

    async fn conn(self: &Arc<Self>) -> Rpc<Arc<Conn>> {
        if let Some(c) = self.conn.read().unwrap().as_ref()
            && c.alive()
        {
            return Ok(c.clone());
        }
        let _g = self.connecting.lock().await;
        if let Some(c) = self.conn.read().unwrap().as_ref()
            && c.alive()
        {
            return Ok(c.clone());
        }
        let t = Instant::now();
        let conn = Arc::new(match &self.cfg.kind {
            Kind::Stdio { .. } => Conn::Stdio(self.spawn().await?),
            Kind::Http { url, headers } => match self.connect_http(url, headers).await {
                Ok(c) => Conn::Http(c),
                // The compatibility rule of the specification: when the POST fails with
                // 400, 404 or 405, try the old HTTP+SSE transport with a GET.
                Err(e) if e.code == OLD_TRANSPORT && self.cfg.protocol != Proto::Modern => Conn::Stdio(self.connect_sse(url, headers).await.map_err(|s| RpcErr::internal(format!("{} Then the old HTTP+SSE transport failed: {}", e.message, s.message)))?),
                Err(e) => return Err(RpcErr::internal(e.message)),
            },
        });
        let i = conn.info();
        log!("{}: connected in {} ms ({} protocol {})", self.name, t.elapsed().as_millis(), if i.modern { "modern" } else { "legacy" }, i.version);
        *self.conn.write().unwrap() = Some(conn.clone());
        // The lists came from the disk cache: the next request reads them from the
        // running server, and the clients learn about a difference.
        if self.lists.read().unwrap().as_ref().is_some_and(|l| l.from_disk) {
            self.stale.store(true, Ordering::Relaxed);
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        Ok(conn)
    }

    async fn spawn(self: &Arc<Self>) -> Rpc<Arc<StdioConn>> {
        let Kind::Stdio { command, env, cwd, inherit_env } = &self.cfg.kind else { unreachable!() };
        let mut cmd = tokio::process::Command::new(&command[0]);
        cmd.args(&command[1..]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).process_group(0);
        cmd.stderr(if LOG_LEVEL.load(Ordering::Relaxed) >= 2 { std::process::Stdio::inherit() } else { std::process::Stdio::null() });
        // A local server does not receive the secrets of the gateway or of other servers.
        if !inherit_env {
            cmd.env_clear();
            for k in SAFE_ENV {
                if let Ok(v) = std::env::var(k) {
                    cmd.env(k, v);
                }
            }
        }
        cmd.envs(env);
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        let mut child = cmd.spawn().map_err(|e| RpcErr::internal(format!("cannot start \"{}\": {e}", command[0])))?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let pid = child.id().unwrap_or(0);
        let conn = Arc::new(StdioConn { out: Out::Stdin(tokio::sync::Mutex::new(stdin)), reader: Mutex::new(None), pending: Mutex::new(HashMap::new()), next: AtomicU64::new(1), alive: AtomicBool::new(true), pid, info: OnceLock::new() });
        // The reader holds a weak link to the server, so a removed server can go away.
        let (c, me) = (conn.clone(), Arc::downgrade(self));
        let name = self.name.clone();
        tokio::spawn(async move {
            let mut r = tokio::io::BufReader::with_capacity(64 * 1024, stdout);
            let mut line = Vec::with_capacity(4096);
            loop {
                line.clear();
                match r.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let Some(server) = me.upgrade() else { break };
                        if let Ok(s) = std::str::from_utf8(&line) {
                            c.on_line(s.trim_end(), &server);
                        }
                    }
                }
            }
            let was_alive = c.alive.swap(false, Ordering::Relaxed);
            c.pending.lock().unwrap().clear();
            let status = child.wait().await;
            if was_alive {
                log!("{name}: the process stopped ({})", status.map(|s| s.to_string()).unwrap_or_default());
            }
        });
        let timeout = Duration::from_secs(self.cfg.timeout.min(120));
        let mut info = None;
        if self.cfg.protocol != Proto::Legacy {
            // The probe of the 2026-07-28 specification: a modern server answers `server/discover`.
            let wait = if self.cfg.protocol == Proto::Modern { timeout } else { Duration::from_secs(5) };
            match conn.request("server/discover", Some(&with_modern_meta(None)), None, wait).await {
                Ok(r) => info = discover_info(&r),
                Err(e) if matches!(e.code, -32022..=-32020) => {
                    conn.stop();
                    return Err(RpcErr::internal(format!("the server does not support protocol {MODERN}: {e}")));
                }
                Err(e) if self.cfg.protocol == Proto::Modern => {
                    conn.stop();
                    return Err(RpcErr::internal(format!("server/discover failed: {e}")));
                }
                Err(e) => debug!("{}: no answer to server/discover ({e}), the gateway uses initialize", self.name),
            }
        }
        if info.is_none() {
            let r = conn.request("initialize", Some(&init_params()), None, timeout).await.map_err(|e| {
                conn.stop();
                RpcErr::internal(format!("initialize failed: {e}"))
            })?;
            info = Some(init_info(&r));
            conn.write("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n".into()).await?;
        }
        let info = info.unwrap();
        // A modern server sends list changes only on a subscription.
        if info.modern && (info.list_changed("tools") || info.list_changed("prompts") || info.list_changed("resources")) {
            let id = conn.next.fetch_add(1, Ordering::Relaxed);
            conn.write(format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"subscriptions/listen\",\"params\":{{\"_meta\":{{{}}},\"notifications\":{{\"toolsListChanged\":true,\"promptsListChanged\":true,\"resourcesListChanged\":true}}}}}}\n", modern_meta())).await?;
        }
        let _ = conn.info.set(info);
        Ok(conn)
    }

    async fn connect_http(&self, url: &str, headers: &std::collections::BTreeMap<String, String>) -> Rpc<HttpConn> {
        let uri: hyper::Uri = url.parse().map_err(|_| RpcErr::internal(format!("\"{url}\" is not a URL")))?;
        let mut hs = Vec::new();
        for (k, v) in headers {
            match (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                (Ok(k), Ok(v)) => hs.push((k, v)),
                _ => return Err(RpcErr::internal(format!("the header \"{k}\" is not valid"))),
            }
        }
        let conn = HttpConn { uri, headers: hs, session: RwLock::new(None), alive: AtomicBool::new(true), next: AtomicU64::new(1), info: OnceLock::new() };
        let timeout = Duration::from_secs(self.cfg.timeout.min(60));
        let mut info = None;
        if self.cfg.protocol != Proto::Legacy {
            let body = format!("{{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"server/discover\",\"params\":{}}}", with_modern_meta(None));
            let r = tokio::time::timeout(timeout, conn.post(body, "server/discover", None, &[], Some(MODERN), true, None)).await.map_err(|_| RpcErr::internal("no answer to server/discover"))??;
            match r.rpc {
                Some(Ok(res)) => info = discover_info(&res),
                Some(Err(e)) if matches!(e.code, -32022..=-32020) => return Err(RpcErr::internal(format!("the server does not support protocol {MODERN}: {e}"))),
                other if self.cfg.protocol == Proto::Modern => return Err(RpcErr::internal(format!("server/discover failed (HTTP {}){}", r.status, other.and_then(|o| o.err()).map(|e| format!(": {e}")).unwrap_or_default()))),
                _ => {}
            }
        }
        if info.is_none() {
            let body = format!("{{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{}}}", init_params());
            let r = tokio::time::timeout(timeout, conn.post(body, "initialize", None, &[], None, false, None)).await.map_err(|_| RpcErr::internal("no answer to initialize"))??;
            let res = match r.rpc {
                Some(Ok(res)) => res,
                Some(Err(e)) => return Err(RpcErr::internal(format!("initialize failed: {e}"))),
                None if matches!(r.status, 400 | 404 | 405) => return Err(RpcErr::new(OLD_TRANSPORT, format!("initialize failed: HTTP {}.", r.status))),
                None => return Err(RpcErr::internal(format!("initialize failed: HTTP {}", r.status))),
            };
            let i = init_info(&res);
            *conn.session.write().unwrap() = r.session;
            let _ = conn.post("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}".into(), "notifications/initialized", None, &[], Some(&i.version), false, None).await;
            info = Some(i);
        }
        let _ = conn.info.set(info.unwrap());
        Ok(conn)
    }

    /// Connect to a remote server that has only the old HTTP+SSE transport (2024-11-05).
    async fn connect_sse(self: &Arc<Self>, url: &str, headers: &std::collections::BTreeMap<String, String>) -> Rpc<Arc<StdioConn>> {
        let uri: hyper::Uri = url.parse().map_err(|_| RpcErr::internal(format!("\"{url}\" is not a URL")))?;
        let hs: Vec<(HeaderName, HeaderValue)> = headers.iter().filter_map(|(k, v)| Some((HeaderName::from_bytes(k.as_bytes()).ok()?, HeaderValue::from_str(v).ok()?))).collect();
        let mut req = hyper::Request::get(uri.clone()).header("accept", "text/event-stream").body(Full::new(Bytes::new())).map_err(|e| RpcErr::internal(e.to_string()))?;
        for (k, v) in &hs {
            req.headers_mut().insert(k.clone(), v.clone());
        }
        let wait = Duration::from_secs(15);
        let resp = tokio::time::timeout(wait, http_client().request(req)).await.map_err(|_| RpcErr::internal("no answer to the GET"))?.map_err(|e| RpcErr::internal(format!("cannot reach the server: {e}")))?;
        let is_sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/event-stream"));
        if !resp.status().is_success() || !is_sse {
            return Err(RpcErr::internal(format!("the GET answered HTTP {} and no event stream", resp.status().as_u16())));
        }
        let mut body = resp.into_body();
        let mut sse = Sse { buf: Vec::new() };
        // The first event names the address for the messages.
        let endpoint = tokio::time::timeout(wait, async {
            loop {
                while let Some((name, data)) = sse.next_event() {
                    if name == "endpoint" {
                        return Some(data);
                    }
                }
                let frame = body.frame().await?.ok()?;
                if let Some(d) = frame.data_ref() {
                    sse.buf.extend_from_slice(d);
                }
            }
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(|| RpcErr::internal("the stream sent no endpoint event"))?;
        let post = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
            endpoint.clone()
        } else {
            format!("{}://{}{}{}", uri.scheme_str().unwrap_or("http"), uri.authority().map(|a| a.as_str()).unwrap_or(""), if endpoint.starts_with('/') { "" } else { "/" }, endpoint)
        };
        let post: hyper::Uri = post.parse().map_err(|_| RpcErr::internal("the endpoint event is not a URL"))?;
        // The messages must go to the same host as the stream.
        if post.authority() != uri.authority() {
            return Err(RpcErr::internal("the endpoint event names a different host"));
        }
        let conn = Arc::new(StdioConn { out: Out::Post { uri: post, headers: hs }, reader: Mutex::new(None), pending: Mutex::new(HashMap::new()), next: AtomicU64::new(1), alive: AtomicBool::new(true), pid: 0, info: OnceLock::new() });
        let (c, me) = (conn.clone(), Arc::downgrade(self));
        let task = tokio::spawn(async move {
            'read: loop {
                while let Some((_, data)) = sse.next_event() {
                    let Some(server) = me.upgrade() else { break 'read };
                    c.on_line(&data, &server);
                }
                match body.frame().await {
                    Some(Ok(frame)) => {
                        if let Some(d) = frame.data_ref() {
                            sse.buf.extend_from_slice(d);
                        }
                    }
                    _ => break,
                }
            }
            c.alive.store(false, Ordering::Relaxed);
            c.pending.lock().unwrap().clear();
        });
        *conn.reader.lock().unwrap() = Some(task.abort_handle());
        let r = conn.request("initialize", Some(&init_params()), None, Duration::from_secs(self.cfg.timeout.min(60))).await.map_err(|e| {
            conn.stop();
            RpcErr::internal(format!("initialize failed: {e}"))
        })?;
        conn.write("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}".into()).await.map_err(|e| RpcErr::internal(e.message))?;
        let _ = conn.info.set(init_info(&r));
        Ok(conn)
    }

    /// Send one request to the origin and return its `result` as JSON text.
    ///
    /// `client_modern` tells which era the client speaks; the gateway fills the gap
    /// between the era of the client and the era of the origin.
    pub async fn call(self: &Arc<Self>, method: &str, params: Option<&str>, name: Option<&str>, extra: &[(String, String)], client_modern: bool, sink: Option<&Sink>) -> Rpc<String> {
        self.touch();
        let mut tried = false;
        loop {
            let conn = match self.conn().await {
                Ok(c) => c,
                Err(e) if e.code == RETRY => return Err(RpcErr::internal(e.message)),
                Err(e) => return Err(e),
            };
            let info = conn.info();
            let fixed;
            let p = if info.modern {
                fixed = with_modern_meta(params);
                Some(fixed.as_str())
            } else if client_modern && params.is_some_and(|p| p.contains(META_PREFIX)) {
                fixed = without_modern_meta(params.unwrap());
                Some(fixed.as_str())
            } else {
                params
            };
            let r = match &*conn {
                Conn::Stdio(c) => c.request(method, p, sink, Duration::from_secs(self.cfg.timeout)).await,
                Conn::Http(c) => match tokio::time::timeout(Duration::from_secs(self.cfg.timeout), c.request(method, p, name, extra, sink)).await {
                    Ok(r) => r,
                    Err(_) => Err(RpcErr::internal(format!("no answer from the server in {} s", self.cfg.timeout))),
                },
            };
            return match r {
                Err(e) if e.code == RETRY && !tried => {
                    tried = true;
                    continue;
                }
                Err(e) if e.code == RETRY => Err(RpcErr::internal(e.message)),
                Err(e) => Err(e),
                Ok(res) if client_modern && !info.modern => Ok(add_result_type(res)),
                Ok(res) if !client_modern && info.modern => to_legacy_result(res),
                Ok(res) => Ok(res),
            };
        }
    }

    /// The lists of the origin: from memory, from the disk cache, or from the origin.
    pub async fn lists(self: &Arc<Self>) -> Rpc<Arc<Lists>> {
        let fresh = |l: &Option<Arc<Lists>>| l.as_ref().filter(|l| !self.stale.load(Ordering::Relaxed) && l.expires.is_none_or(|e| Instant::now() < e)).cloned();
        if let Some(l) = fresh(&self.lists.read().unwrap()) {
            return Ok(l);
        }
        let _g = self.listing.lock().await;
        if let Some(l) = fresh(&self.lists.read().unwrap()) {
            return Ok(l);
        }
        let old = self.lists.read().unwrap().clone();
        // A local server that is not running: use the lists of its last run, and do not start it.
        if old.is_none()
            && !self.is_connected()
            && let Some(l) = self.cache_file.as_deref().and_then(read_cache)
        {
            debug!("{}: lists from the disk cache", self.name);
            let l = Arc::new(l);
            *self.lists.write().unwrap() = Some(l.clone());
            return Ok(l);
        }
        self.stale.store(false, Ordering::Relaxed);
        let new = match self.fetch_lists().await {
            Ok(n) => n,
            Err(e) => {
                self.stale.store(true, Ordering::Relaxed);
                return Err(e);
            }
        };
        let changed = old.as_ref().is_some_and(|o| o.tools != new.tools || o.prompts != new.prompts || o.resources != new.resources || o.templates != new.templates);
        if let Some(f) = &self.cache_file
            && (changed || old.is_none())
        {
            write_cache(f, &new);
        }
        let new = Arc::new(new);
        *self.lists.write().unwrap() = Some(new.clone());
        if changed {
            log!("{}: the lists changed", self.name);
            self.generation.fetch_add(1, Ordering::Relaxed);
            let _ = self.changes.send(self.name.as_str().into());
        }
        Ok(new)
    }

    async fn fetch_lists(self: &Arc<Self>) -> Rpc<Lists> {
        let info = self.conn().await.map_err(|e| if e.code == RETRY { RpcErr::internal(e.message) } else { e })?.info().clone();
        let mut l = Lists { info: info.clone(), tools: vec![], prompts: vec![], resources: vec![], templates: vec![], expires: None, from_disk: false };
        let mut ttl: Option<f64> = None;
        for (method, cap) in [("tools/list", "tools"), ("prompts/list", "prompts"), ("resources/list", "resources"), ("resources/templates/list", "resources")] {
            if !info.has(cap) {
                continue;
            }
            let mut cursor: Option<String> = None;
            for _ in 0..1000 {
                let params = cursor.as_ref().map(|c| format!("{{\"cursor\":{}}}", json_str(c)));
                let res = match self.call(method, params.as_deref(), None, &[], false, None).await {
                    Ok(r) => r,
                    // Some servers declare a capability and do not have the list method.
                    Err(e) if method != "tools/list" => {
                        debug!("{}: {method} failed: {e}", self.name);
                        break;
                    }
                    Err(e) => return Err(e),
                };
                let page: Page = serde_json::from_str(&res).map_err(|e| RpcErr::internal(format!("{method}: the answer of the server is not valid: {e}")))?;
                l.tools.extend(page.tools.iter().filter_map(|t| parse_tool(t.get())));
                let named = |v: &[&RawValue], pick: fn(Named) -> String| v.iter().filter_map(|r| serde_json::from_str::<Named>(r.get()).ok().map(|n| (pick(n), r.get().to_string()))).filter(|(k, _)| !k.is_empty()).collect::<Vec<_>>();
                l.prompts.extend(named(&page.prompts, |n| n.name));
                l.resources.extend(named(&page.resources, |n| n.uri));
                l.templates.extend(named(&page.templates, |n| n.uri_template));
                if let Some(t) = page.ttl_ms {
                    ttl = Some(ttl.map_or(t, |x| x.min(t)));
                }
                cursor = page.next.filter(|c| !c.is_empty());
                if cursor.is_none() {
                    break;
                }
            }
        }
        // When to read the lists again: the hint of the origin, but not more often than
        // each 10 s; else the `refresh` setting; never for an origin that reports changes.
        let secs = match ttl {
            Some(t) if info.modern => Some((t / 1000.0).max(10.0) as u64),
            _ if self.cfg.refresh > 0 => Some(self.cfg.refresh),
            _ => None,
        };
        l.expires = secs.map(|s| Instant::now() + Duration::from_secs(s));
        Ok(l)
    }
}

fn init_params() -> String {
    format!("{{\"protocolVersion\":\"{}\",\"capabilities\":{{}},\"clientInfo\":{{\"name\":\"plugcode\",\"version\":\"{VERSION}\"}}}}", LEGACY[0])
}

fn init_info(result: &str) -> Info {
    let f = fields(result);
    let get = |k: &str| f.as_ref().and_then(|f| f.get(k));
    Info { modern: false, version: get("protocolVersion").and_then(|v| serde_json::from_str::<String>(v).ok()).unwrap_or_else(|| LEGACY[0].into()), caps: get("capabilities").unwrap_or("{}").to_string(), instructions: get("instructions").and_then(|v| serde_json::from_str::<String>(v).ok()) }
}

/// `None` when the result is not a modern `DiscoverResult`.
fn discover_info(result: &str) -> Option<Info> {
    let f = fields(result)?;
    let versions: Vec<String> = serde_json::from_str(f.get("supportedVersions")?).ok()?;
    if !versions.iter().any(|v| v == MODERN) {
        return None;
    }
    Some(Info { modern: true, version: MODERN.into(), caps: f.get("capabilities").unwrap_or("{}").to_string(), instructions: f.get_str("instructions") })
}

/// A result of a modern origin, for a legacy client: remove the members that only the
/// modern era has. `_meta` stays: the servers of 2026 send `serverInfo` there to legacy
/// clients too, and a client ignores the keys that it does not know.
fn to_legacy_result(res: String) -> Rpc<String> {
    let Some(f) = fields(&res) else { return Ok(res) };
    if f.get("resultType").is_some_and(|t| t != "\"complete\"") {
        return Err(RpcErr::internal("the server asks the client for input, and that needs a client that speaks protocol 2026-07-28"));
    }
    const ERA: [&str; 3] = ["resultType", "ttlMs", "cacheScope"];
    if !f.0.iter().any(|(k, _)| ERA.contains(&k.as_str())) {
        return Ok(res);
    }
    Ok(f.write(&[("resultType", None), ("ttlMs", None), ("cacheScope", None)]))
}

/// A result of a legacy origin, for a modern client: every result has a `resultType`.
pub fn add_result_type(res: String) -> String {
    match fields(&res) {
        Some(f) if f.get("resultType").is_none() => f.write(&[("resultType", Some("\"complete\""))]),
        _ => res,
    }
}

#[derive(Deserialize)]
struct CacheFile<'a> {
    modern: bool,
    version: String,
    #[serde(borrow)]
    caps: &'a RawValue,
    instructions: Option<String>,
    #[serde(borrow)]
    tools: Vec<&'a RawValue>,
    #[serde(borrow)]
    prompts: Vec<(String, &'a RawValue)>,
    #[serde(borrow)]
    resources: Vec<(String, &'a RawValue)>,
    #[serde(borrow)]
    templates: Vec<(String, &'a RawValue)>,
}

fn read_cache(path: &std::path::Path) -> Option<Lists> {
    let text = std::fs::read_to_string(path).ok()?;
    let c: CacheFile = serde_json::from_str(&text).ok()?;
    let own = |v: Vec<(String, &RawValue)>| v.into_iter().map(|(k, r)| (k, r.get().to_string())).collect();
    Some(Lists { info: Info { modern: c.modern, version: c.version, caps: c.caps.get().to_string(), instructions: c.instructions }, tools: c.tools.iter().filter_map(|t| parse_tool(t.get())).collect(), prompts: own(c.prompts), resources: own(c.resources), templates: own(c.templates), expires: None, from_disk: true })
}

fn write_cache(path: &std::path::Path, l: &Lists) {
    let pairs = |v: &[(String, String)]| v.iter().map(|(k, r)| format!("[{},{r}]", json_str(k))).collect::<Vec<_>>().join(",");
    let text = format!(
        "{{\"modern\":{},\"version\":{},\"caps\":{},\"instructions\":{},\"tools\":[{}],\"prompts\":[{}],\"resources\":[{}],\"templates\":[{}]}}",
        l.info.modern,
        json_str(&l.info.version),
        l.info.caps,
        l.info.instructions.as_deref().map(json_str).unwrap_or_else(|| "null".into()),
        l.tools.iter().map(|t| t.raw.as_str()).collect::<Vec<_>>().join(","),
        pairs(&l.prompts),
        pairs(&l.resources),
        pairs(&l.templates)
    );
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modern_meta_is_added_once() {
        let a = with_modern_meta(None);
        assert!(a.contains(META_VERSION));
        assert_eq!(with_modern_meta(Some(&a)), a);
        let b = with_modern_meta(Some(r#"{"name":"x","_meta":{"progressToken":7}}"#));
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["_meta"]["progressToken"], 7);
        assert_eq!(v["_meta"][META_VERSION], MODERN);
        assert_eq!(v["name"], "x");
        let c = with_modern_meta(Some(r#"{"name":"x","_meta":{}}"#));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&c).unwrap()["_meta"][META_VERSION], MODERN);
    }

    #[test]
    fn modern_meta_is_removed_for_a_legacy_server() {
        let p = with_modern_meta(Some(r#"{"name":"x","_meta":{"progressToken":7}}"#));
        assert_eq!(without_modern_meta(&p), r#"{"name":"x","_meta":{"progressToken":7}}"#);
        let p = with_modern_meta(Some(r#"{"name":"x","arguments":{"a":1}}"#));
        assert_eq!(without_modern_meta(&p), r#"{"name":"x","arguments":{"a":1}}"#);
        assert_eq!(without_modern_meta(r#"{"name":"io.modelcontextprotocol/x"}"#), r#"{"name":"io.modelcontextprotocol/x"}"#);
    }

    #[test]
    fn sse_events_are_split() {
        let mut s = Sse { buf: b": ping\n\nevent: message\ndata: {\"a\":1}\n\ndata: {\"b\":".to_vec() };
        assert_eq!(s.next().unwrap(), "{\"a\":1}");
        assert!(s.next().is_none());
        s.buf.extend_from_slice(b"2}\r\n\r\n");
        assert_eq!(s.next().unwrap(), "{\"b\":2}");
    }

    #[test]
    fn header_params_follow_properties_only() {
        let t = parse_tool(r#"{"name":"q","inputSchema":{"type":"object","properties":{"region":{"type":"string","x-mcp-header":"Region"},"o":{"type":"object","properties":{"n":{"type":"integer","x-mcp-header":"N"}}},"l":{"type":"array","items":{"properties":{"z":{"x-mcp-header":"Z"}}}}}}}"#).unwrap();
        assert_eq!(t.hdrs.len(), 2);
        let h = param_headers(&t, r#"{"name":"q","arguments":{"region":"us","o":{"n":4}}}"#);
        assert_eq!(h, vec![("Region".to_string(), "us".to_string()), ("N".to_string(), "4".to_string())]);
    }

    #[test]
    fn modern_results_become_legacy_results() {
        let r = to_legacy_result(r#"{"content":[{"type":"text","text":"x"}],"resultType":"complete","_meta":{"io.modelcontextprotocol/serverInfo":{"name":"a"}}}"#.into()).unwrap();
        assert_eq!(r, r#"{"content":[{"type":"text","text":"x"}],"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"a"}}}"#);
        let r = to_legacy_result(r#"{"contents":[],"resultType":"complete","ttlMs":5,"cacheScope":"public","_meta":{"k":1}}"#.into()).unwrap();
        assert_eq!(r, r#"{"contents":[],"_meta":{"k":1}}"#);
        assert!(to_legacy_result(r#"{"resultType":"input_required","inputRequests":{}}"#.into()).is_err());
        assert_eq!(to_legacy_result(r#"{"content":[]}"#.into()).unwrap(), r#"{"content":[]}"#);
    }

    #[test]
    fn result_type_is_added_to_legacy_results() {
        assert_eq!(add_result_type(r#"{"content":[]}"#.into()), r#"{"content":[],"resultType":"complete"}"#);
        assert_eq!(add_result_type(r#"{"resultType":"complete"}"#.into()), r#"{"resultType":"complete"}"#);
        assert_eq!(add_result_type("{}".into()), r#"{"resultType":"complete"}"#);
    }
}
