//! The local configuration interface: `plugcode ui`.
//!
//! It is one page and a small API that reads and writes the configuration file. The
//! gateway reads the file again when it changes, so the interface needs no other link to
//! the gateway.
//!
//! The interface can write commands that the gateway then starts. So it is closed:
//! - it runs only when you start `plugcode ui`, and it listens only on 127.0.0.1;
//! - each run has a new key, and the API answers only a request with that key;
//! - a request with a `Host` that is not a loopback name, or with the `Origin` of another
//!   site, is refused (DNS rebinding and cross-site requests).

use crate::config::Config;
use crate::util::*;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::HeaderValue;
use hyper::{Method, Request, Response};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const PAGE: &str = include_str!("ui.html");
const MAX_BODY: usize = 1 << 20;

pub struct Ui {
    pub cfg_path: PathBuf,
    pub key_hash: [u8; 32],
}

type Resp = Response<Full<Bytes>>;

fn reply(status: u16, ctype: &'static str, body: impl Into<Bytes>) -> Resp {
    let mut r = Response::new(Full::new(body.into()));
    *r.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::OK);
    let h = r.headers_mut();
    h.insert("content-type", HeaderValue::from_static(ctype));
    h.insert("cache-control", HeaderValue::from_static("no-store"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    r
}

fn ok(v: Value) -> Resp {
    reply(200, "application/json", v.to_string())
}

fn fail(status: u16, msg: impl std::fmt::Display) -> Resp {
    reply(status, "application/json", json!({"error": msg.to_string()}).to_string())
}

fn loopback_host(host: &str) -> bool {
    let h = host.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(h, _)| h);
    matches!(h, "localhost" | "127.0.0.1" | "[::1]")
}

pub async fn serve(ui: Arc<Ui>, listener: tokio::net::TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let ui = ui.clone();
        tokio::spawn(async move {
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(Duration::from_secs(15));
            let svc = hyper::service::service_fn(move |req| route(ui.clone(), req));
            let _ = http.serve_connection(hyper_util::rt::TokioIo::new(stream), svc).await;
        });
    }
}

async fn route(ui: Arc<Ui>, req: Request<Incoming>) -> Result<Resp, Infallible> {
    let mut hosts = req.headers().get_all("host").iter();
    let host = match (hosts.next().and_then(|h| h.to_str().ok()), hosts.next()) {
        (Some(h), None) if loopback_host(h) => h.to_string(),
        _ => return Ok(fail(403, "this interface answers only on a loopback address")),
    };
    if let Some(origin) = req.headers().get("origin") {
        if origin.to_str().ok() != Some(&format!("http://{host}")) {
            return Ok(fail(403, "the request comes from another site"));
        }
    }
    let path = req.uri().path().to_string();
    if !path.starts_with("/api/") {
        if req.method() != Method::GET || path != "/" {
            return Ok(fail(404, "not found"));
        }
        let mut r = reply(200, "text/html; charset=utf-8", PAGE);
        let h = r.headers_mut();
        // The page has all of its code and style in it, and it talks only to this server.
        h.insert("content-security-policy", HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src data:; font-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"));
        h.insert("x-frame-options", HeaderValue::from_static("DENY"));
        h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
        return Ok(r);
    }
    let key = req.headers().get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    if !ct_eq(&sha256(key.as_bytes()), &ui.key_hash) {
        return Ok(fail(401, "the key is wrong or missing. Open the address that `plugcode ui` printed"));
    }
    let method = req.method().clone();
    let body = match Limited::new(req.into_body(), MAX_BODY).collect().await {
        Ok(b) => b.to_bytes(),
        Err(_) => return Ok(fail(413, "the request is too large")),
    };
    let input = || serde_json::from_slice::<Value>(&body).map_err(|e| format!("the request is not JSON: {e}"));
    let out = match (method, path.as_str()) {
        (Method::GET, "/api/state") => state(&ui).await,
        (Method::PUT, "/api/config") => input().and_then(|v| save(&ui, &v)),
        (Method::POST, "/api/token") => {
            let t = new_token();
            Ok(json!({"token": t, "sha256": hex(&sha256(t.as_bytes()))}))
        }
        (Method::POST, "/api/probe") => match input() {
            Ok(v) => probe(&v).await,
            Err(e) => Err(e),
        },
        _ => return Ok(fail(404, "not found")),
    };
    Ok(match out {
        Ok(v) => ok(v),
        Err(e) => fail(400, e),
    })
}

/// The file as it is written (with `${NAME}` not replaced), and what the gateway does.
async fn state(ui: &Ui) -> Result<Value, String> {
    let text = match std::fs::read_to_string(&ui.cfg_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", ui.cfg_path.display())),
    };
    let raw: toml::Value = toml::from_str(&text).map_err(|e| format!("{} has an error. Correct it in a text editor: {e}", ui.cfg_path.display()))?;
    let config = serde_json::to_value(&raw).map_err(|e| e.to_string())?;
    let problem = Config::parse(&text).err();
    let listen = config.get("listen").and_then(Value::as_str).unwrap_or("127.0.0.1:8808").to_string();
    let running = match listen.parse::<std::net::SocketAddr>() {
        Ok(a) => matches!(tokio::time::timeout(Duration::from_millis(400), tokio::net::TcpStream::connect(a)).await, Ok(Ok(_))),
        Err(_) => false,
    };
    Ok(json!({"version": VERSION, "path": ui.cfg_path.display().to_string(), "config": config, "problem": problem, "listen": listen, "running": running}))
}

/// Check the new configuration, keep a copy of the old file, and write the new one.
fn save(ui: &Ui, v: &Value) -> Result<Value, String> {
    let text = to_toml(v)?;
    Config::parse(&text)?;
    let path = &ui.cfg_path;
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot make {}: {e}", d.display()))?;
    }
    let with = |ext: &str| {
        let mut p = path.clone().into_os_string();
        p.push(ext);
        PathBuf::from(p)
    };
    if path.exists() {
        std::fs::copy(path, with(".bak")).map_err(|e| format!("cannot keep a copy of the old file: {e}"))?;
        private(&with(".bak"));
    }
    // Write a new file and put it in the place of the old one in one step, so the gateway
    // never reads half a file.
    let tmp = with(".new");
    std::fs::write(&tmp, &text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    private(&tmp);
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(json!({"saved": true}))
}

fn private(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

/// Connect to one server and get its tools, so the page can show them.
/// Input: `{"name": "files", "server": {"command": [...]}}`.
async fn probe(v: &Value) -> Result<Value, String> {
    let name = v.get("name").and_then(Value::as_str).ok_or("the server has no name")?;
    let server = v.get("server").filter(|s| s.is_object()).ok_or("the server has no definition")?;
    let text = to_toml(&json!({"cache_dir": "off", "servers": {name: server}}))?;
    let cfg = Config::parse(&text)?;
    let app = crate::gateway::App::new(PathBuf::new(), cfg);
    let s = app.state().servers.get(name).cloned().ok_or("the server has no definition")?;
    let lists = tokio::time::timeout(Duration::from_secs(30), s.lists()).await;
    let out = match lists {
        Ok(Ok(l)) => {
            let tools: Vec<Value> = l
                .tools
                .iter()
                .map(|t| {
                    let d = serde_json::from_str::<Value>(&t.raw).ok().and_then(|v| v.get("description").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
                    json!({"name": t.name, "description": d})
                })
                .collect();
            Ok(json!({"tools": tools, "prompts": l.prompts.len(), "resources": l.resources.len() + l.templates.len()}))
        }
        Ok(Err(e)) => Err(e.message.to_string()),
        Err(_) => Err("the server did not answer in 30 s".to_string()),
    };
    crate::stop_all(&app).await;
    out
}

fn toml_key(k: &str) -> String {
    if !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { k.to_string() } else { toml_str(k) }
}

/// A TOML basic string. The escapes of JSON are all correct in TOML; DEL is the one
/// character that JSON does not escape and TOML refuses.
fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default().replace('\u{7f}', "\\u007F")
}

fn toml_value(v: &Value, what: &str) -> Result<String, String> {
    Ok(match v {
        Value::String(s) => toml_str(s),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        Value::Array(a) => format!("[{}]", a.iter().map(|x| toml_value(x, what)).collect::<Result<Vec<_>, _>>()?.join(", ")),
        Value::Object(o) => {
            let items = o.iter().map(|(k, x)| Ok(format!("{} = {}", toml_key(k), toml_value(x, what)?))).collect::<Result<Vec<_>, String>>()?;
            if items.is_empty() { "{}".into() } else { format!("{{ {} }}", items.join(", ")) }
        }
        _ => return Err(format!("{what}: this value cannot be written")),
    })
}

/// Write the configuration as TOML text: the top-level keys, then one table for each
/// server and each endpoint.
pub fn to_toml(v: &Value) -> Result<String, String> {
    let top = v.as_object().ok_or("the configuration is not an object")?;
    let mut out = String::from("# plugcode configuration. Written by `plugcode ui`; you can also edit it by hand.\n# The gateway reads this file again when it changes.\n\n");
    for (k, x) in top {
        if k != "servers" && k != "endpoints" && !x.is_null() {
            out.push_str(&format!("{} = {}\n", toml_key(k), toml_value(x, k)?));
        }
    }
    for group in ["servers", "endpoints"] {
        let Some(tables) = top.get(group).filter(|t| !t.is_null()) else { continue };
        for (name, t) in tables.as_object().ok_or(format!("{group} is not an object"))? {
            out.push_str(&format!("\n[{group}.{}]\n", toml_key(name)));
            for (k, x) in t.as_object().ok_or(format!("{group}.{name} is not an object"))? {
                if !x.is_null() {
                    out.push_str(&format!("{} = {}\n", toml_key(k), toml_value(x, &format!("{group}.{name}.{k}"))?));
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_round_trip() {
        let v = json!({
            "listen": "127.0.0.1:8808",
            "max_body": 1000,
            "servers": {
                "files": {"command": ["npx", "-y", "a \"b\" \\ c\nd"], "env": {"A_B": "x", "odd key": "${HOME}/é"}, "inherit_env": false},
                "notes": {"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${T}"}, "timeout": 30}
            },
            "endpoints": {"all": {"servers": ["files", "notes"], "auth": "none", "tools": ["files__*"], "deny": [], "prefix": true}}
        });
        let text = to_toml(&v).unwrap();
        let back: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), v, "{text}");
        assert!(to_toml(&json!({"servers": {"a": {"timeout": 1.5}}})).is_err());
        assert!(to_toml(&json!([1])).is_err());
    }

    #[test]
    fn only_loopback_hosts() {
        assert!(loopback_host("127.0.0.1:8809") && loopback_host("localhost:8809") && loopback_host("[::1]:8809"));
        assert!(!loopback_host("evil.example:8809") && !loopback_host("127.0.0.1.evil.example") && !loopback_host(""));
    }
}
