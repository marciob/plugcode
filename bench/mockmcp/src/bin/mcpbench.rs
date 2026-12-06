//! mcpbench: a closed-loop load generator for one MCP request over Streamable HTTP.
//!
//!   mcpbench --url URL --body JSON [--header 'K: V']... [--expect TEXT]
//!            [--concurrency C] [--duration SECS | --requests N] [--warmup SECS]
//!
//! Each worker keeps one HTTP/1.1 connection and sends the same request again and again.
//! The text `__ID__` in the body becomes a JSON-RPC id that is different for each request.
//! With `--init 1`, each worker first does the `initialize` handshake of the legacy
//! protocol and then sends its own `Mcp-Session-Id`, as a real client does.
//! An answer counts as correct only when its body contains the --expect text; the body can
//! be JSON or a Server-Sent Events stream. The output is one JSON object with the latencies
//! in microseconds.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::body::Body as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct Opt {
    url: hyper::Uri,
    body: Bytes,
    headers: Vec<(String, String)>,
    expect: String,
    concurrency: usize,
    duration: f64,
    requests: u64,
    warmup: f64,
    init: bool,
}

async fn connect(uri: &hyper::Uri) -> Option<hyper::client::conn::http1::SendRequest<Full<Bytes>>> {
    let addr = format!("{}:{}", uri.host()?, uri.port_u16().unwrap_or(80));
    let s = tokio::net::TcpStream::connect(addr).await.ok()?;
    let _ = s.set_nodelay(true);
    let (tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.ok()?;
    tokio::spawn(conn);
    Some(tx)
}

type Tx = hyper::client::conn::http1::SendRequest<Full<Bytes>>;

fn request(o: &Opt, body: Bytes, session: Option<&str>) -> Option<Request<Full<Bytes>>> {
    let mut b = Request::post(o.url.path_and_query().map(|p| p.as_str()).unwrap_or("/"))
        .header("host", o.url.authority().map(|a| a.as_str()).unwrap_or("localhost"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    for (k, v) in &o.headers {
        b = b.header(k.as_str(), v.as_str());
    }
    if let Some(s) = session {
        b = b.header("mcp-session-id", s).header("mcp-protocol-version", "2025-06-18");
    }
    b.body(Full::new(body)).ok()
}

/// Read a whole answer. `Some((status ok, body, reusable))`. For an event stream, the
/// answer is complete when the JSON-RPC response arrived; a gateway that keeps the stream
/// open after that makes the connection not reusable.
async fn read(resp: hyper::Response<hyper::body::Incoming>) -> Option<(bool, Vec<u8>, bool)> {
    let ok = resp.status().is_success();
    let sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/event-stream"));
    let mut body = resp.into_body();
    let mut buf = Vec::new();
    let done = |buf: &[u8]| buf.windows(9).any(|w| w == b"\"result\":") || buf.windows(8).any(|w| w == b"\"error\":");
    while let Some(frame) = body.frame().await {
        let frame = frame.ok()?;
        if let Some(d) = frame.data_ref() {
            buf.extend_from_slice(d);
            if sse && done(&buf) && buf.ends_with(b"\n\n") {
                if body.is_end_stream() {
                    return Some((ok, buf, true));
                }
                let more = tokio::time::timeout(Duration::from_millis(200), body.frame()).await;
                return Some((ok, buf, matches!(more, Ok(None))));
            }
        }
    }
    Some((ok, buf, true))
}

/// The `initialize` handshake. Returns the session id, when the gateway gives one.
async fn init(tx: &mut Tx, o: &Opt) -> Option<Option<String>> {
    let body = Bytes::from_static(br#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"mcpbench","version":"1"}}}"#);
    let resp = tx.send_request(request(o, body, None)?).await.ok()?;
    let sid = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    let (ok, _, reusable) = read(resp).await?;
    if !ok || !reusable {
        return None;
    }
    tx.ready().await.ok()?;
    let note = Bytes::from_static(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let resp = tx.send_request(request(o, note, sid.as_deref())?).await.ok()?;
    read(resp).await?;
    tx.ready().await.ok()?;
    Some(sid)
}

/// Send one request. `Some((correct, reusable))`: an answer came, and the connection can
/// or cannot take one more request. `None`: the connection failed.
async fn one(tx: &mut Tx, o: &Opt, id: u64, session: Option<&str>) -> Option<(bool, bool)> {
    let body = match o.body.windows(6).position(|w| w == b"__ID__") {
        Some(i) => Bytes::from([&o.body[..i], id.to_string().as_bytes(), &o.body[i + 6..]].concat()),
        None => o.body.clone(),
    };
    let resp = tx.send_request(request(o, body, session)?).await.ok()?;
    let (ok, buf, reusable) = read(resp).await?;
    let found = o.expect.is_empty() || buf.windows(o.expect.len()).any(|w| w == o.expect.as_bytes());
    Some((ok && found, reusable))
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mut o = Opt { url: "http://127.0.0.1/".parse().unwrap(), body: Bytes::new(), headers: vec![], expect: String::new(), concurrency: 1, duration: 0.0, requests: 0, warmup: 0.0, init: false };
    let mut i = 0;
    while i + 1 < a.len() {
        let v = a[i + 1].clone();
        match a[i].as_str() {
            "--url" => o.url = v.parse().expect("url"),
            "--body" => o.body = Bytes::from(v),
            "--header" => {
                let (k, val) = v.split_once(':').expect("header");
                o.headers.push((k.trim().to_string(), val.trim().to_string()));
            }
            "--expect" => o.expect = v,
            "--concurrency" => o.concurrency = v.parse().expect("concurrency"),
            "--duration" => o.duration = v.parse().expect("duration"),
            "--requests" => o.requests = v.parse().expect("requests"),
            "--warmup" => o.warmup = v.parse().expect("warmup"),
            "--init" => o.init = v == "1",
            x => panic!("unknown option {x}"),
        }
        i += 2;
    }
    let o = Arc::new(o);
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(o.concurrency.clamp(1, 4)).enable_all().build().unwrap();
    rt.block_on(async move {
        let stop = Arc::new(AtomicBool::new(false));
        let measuring = Arc::new(AtomicBool::new(o.warmup == 0.0));
        let left = Arc::new(AtomicU64::new(if o.requests > 0 { o.requests } else { u64::MAX }));
        let mut tasks = Vec::new();
        for w in 0..o.concurrency as u64 {
            let (o, stop, measuring, left) = (o.clone(), stop.clone(), measuring.clone(), left.clone());
            tasks.push(tokio::spawn(async move {
                let (mut lat, mut errors, mut reconnects) = (Vec::<u32>::with_capacity(1 << 16), 0u64, 0u64);
                let mut tx: Option<Tx> = None;
                let mut session: Option<String> = None;
                let mut inited = false;
                let mut id = w * 1_000_000_000;
                while !stop.load(Ordering::Relaxed) {
                    if tx.is_none() {
                        tx = connect(&o.url).await;
                        if tx.is_none() {
                            if measuring.load(Ordering::Relaxed) {
                                errors += 1;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            continue;
                        }
                    }
                    if o.init && !inited {
                        match init(tx.as_mut().unwrap(), &o).await {
                            Some(s) => {
                                session = s;
                                inited = true;
                            }
                            None => {
                                if measuring.load(Ordering::Relaxed) {
                                    errors += 1;
                                }
                                tx = None;
                                tokio::time::sleep(Duration::from_millis(20)).await;
                                continue;
                            }
                        }
                    }
                    id += 1;
                    if measuring.load(Ordering::Relaxed) && left.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1)).is_err() {
                        break;
                    }
                    let t = Instant::now();
                    let r = tokio::time::timeout(Duration::from_secs(30), one(tx.as_mut().unwrap(), &o, id, session.as_deref())).await;
                    let us = t.elapsed().as_micros() as u32;
                    let m = measuring.load(Ordering::Relaxed);
                    match r {
                        Ok(Some((good, reusable))) => {
                            if m && good {
                                lat.push(us)
                            } else if m {
                                errors += 1
                            }
                            // A wrong answer can mean that the session ended.
                            if !good {
                                inited = false;
                            }
                            // hyper says when the connection cannot take one more request.
                            if !reusable || tx.as_mut().unwrap().ready().await.is_err() {
                                tx = None;
                                reconnects += 1;
                            }
                        }
                        _ => {
                            if m {
                                errors += 1
                            }
                            tx = None;
                        }
                    }
                }
                (lat, errors, reconnects)
            }));
        }
        if o.warmup > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(o.warmup)).await;
            measuring.store(true, Ordering::Relaxed);
        }
        let t0 = Instant::now();
        if o.duration > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(o.duration)).await;
            stop.store(true, Ordering::Relaxed);
        }
        let (mut lat, mut errors, mut reconnects) = (Vec::new(), 0, 0);
        for t in tasks {
            let (l, e, r) = t.await.unwrap();
            lat.extend(l);
            errors += e;
            reconnects += r;
        }
        let secs = t0.elapsed().as_secs_f64();
        lat.sort_unstable();
        let p = |q: f64| if lat.is_empty() { 0 } else { lat[((lat.len() - 1) as f64 * q) as usize] };
        let mean = if lat.is_empty() { 0.0 } else { lat.iter().map(|&x| x as f64).sum::<f64>() / lat.len() as f64 };
        println!(
            "{{\"ok\":{},\"errors\":{},\"reconnects\":{},\"seconds\":{:.3},\"rps\":{:.1},\"mean_us\":{:.1},\"p50_us\":{},\"p90_us\":{},\"p99_us\":{},\"max_us\":{}}}",
            lat.len(), errors, reconnects, secs, lat.len() as f64 / secs, mean, p(0.5), p(0.9), p(0.99), p(1.0)
        );
    });
}
