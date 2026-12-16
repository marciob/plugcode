//! The built-in authorization server, for endpoints with `auth = "login"`.
//!
//! A client (claude.ai, ChatGPT, Cursor) registers itself (RFC 7591, or a Client ID
//! Metadata Document), sends the owner to the login page, and gets a code. The owner types
//! the password of `[login]`. The client trades the code for an access token (a JWT signed
//! with the key of the gateway, for one endpoint) and a refresh token. PKCE (S256) and the
//! `resource` parameter (RFC 8707) are necessary.
//!
//! Files, next to the configuration file, mode 600:
//! - `plugcode-oauth.key`: the signing key (PKCS#8). Delete it to make all tokens invalid.
//! - `plugcode-oauth.json`: registered clients and refresh tokens (only their SHA-256).

use crate::config::OAuthCfg;
use crate::gateway::App;
use crate::jwt::{self, Jwk, Key, Refusal};
use crate::util::*;
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::header::HeaderValue;
use hyper::{Method, Request, Response, StatusCode};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Resp = Response<crate::server::Body>;

const ACCESS_LIFE: u64 = 3600;
const REFRESH_LIFE: u64 = 30 * 24 * 3600;
const CODE_LIFE: Duration = Duration::from_secs(60);
const PAGE_LIFE: Duration = Duration::from_secs(600);
const MAX_CLIENTS: usize = 1000;
/// Wrong passwords: at most this many in one minute, for all clients together.
const MAX_FAILS: usize = 5;
const PBKDF2_ITERATIONS: u32 = 600_000;

// ───────────────────────────── password ─────────────────────────────

pub fn password_format_ok(s: &str) -> bool {
    parse_hash(s).is_some()
}

fn parse_hash(s: &str) -> Option<(u32, Vec<u8>, Vec<u8>)> {
    let mut p = s.split('$');
    let (Some("pbkdf2-sha256"), Some(it), Some(salt), Some(hash), None) = (p.next(), p.next(), p.next(), p.next(), p.next()) else { return None };
    let it: u32 = it.parse().ok().filter(|i| *i >= 100_000)?;
    let (salt, hash) = (unbase64(salt)?, unbase64(hash)?);
    (salt.len() >= 16 && hash.len() == 32).then_some((it, salt, hash))
}

pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    SystemRandom::new().fill(&mut salt).expect("the system random source failed");
    let mut out = [0u8; 32];
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, std::num::NonZeroU32::new(PBKDF2_ITERATIONS).unwrap(), &salt, password.as_bytes(), &mut out);
    format!("pbkdf2-sha256${PBKDF2_ITERATIONS}${}${}", base64(&salt, true), base64(&out, true))
}

fn password_ok(stored: &str, given: &str) -> bool {
    let Some((it, salt, hash)) = parse_hash(stored) else { return false };
    ring::pbkdf2::verify(ring::pbkdf2::PBKDF2_HMAC_SHA256, std::num::NonZeroU32::new(it).unwrap(), &salt, given.as_bytes(), &hash).is_ok()
}

// ───────────────────────────── state ─────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
struct Client {
    name: String,
    redirect_uris: Vec<String>,
    created: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct Refresh {
    client_id: String,
    resource: String,
    expires: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    #[serde(default)]
    clients: BTreeMap<String, Client>,
    /// hex SHA-256 of the refresh token → its data.
    #[serde(default)]
    refresh: BTreeMap<String, Refresh>,
}

/// A login page that is open: the checked parameters of `/oauth/authorize`.
struct Pending {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    state: Option<String>,
    resource: String,
    created: Instant,
}

struct Code {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    resource: String,
    created: Instant,
}

struct Inner {
    saved: Saved,
    pending: HashMap<String, Pending>,
    codes: HashMap<String, Code>,
    fails: VecDeque<Instant>,
    /// Client ID Metadata Documents: URL → (client, time of the fetch).
    cimd: HashMap<String, (Client, Instant)>,
}

pub struct Authz {
    key: EcdsaKeyPair,
    kid: String,
    state_path: PathBuf,
    inner: Mutex<Inner>,
}

fn private_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn random_id(prefix: &str) -> String {
    let mut b = [0u8; 32];
    SystemRandom::new().fill(&mut b).expect("the system random source failed");
    format!("{prefix}{}", base64(&b, true))
}

impl Authz {
    fn open(dir: &Path) -> Result<Authz, String> {
        let key_path = dir.join("plugcode-oauth.key");
        let rng = SystemRandom::new();
        let p8 = match std::fs::read(&key_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let p8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(|_| "cannot make a key")?;
                private_write(&key_path, p8.as_ref()).map_err(|e| format!("cannot write {}: {e}", key_path.display()))?;
                p8.as_ref().to_vec()
            }
            Err(e) => return Err(format!("cannot read {}: {e}", key_path.display())),
        };
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &p8, &rng).map_err(|_| format!("{} is not a P-256 key", key_path.display()))?;
        let kid = hex(&sha256(key.public_key().as_ref()))[..16].to_string();
        let state_path = dir.join("plugcode-oauth.json");
        let saved = match std::fs::read(&state_path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", state_path.display()))?,
            Err(_) => Saved::default(),
        };
        Ok(Authz { key, kid, state_path, inner: Mutex::new(Inner { saved, pending: HashMap::new(), codes: HashMap::new(), fails: VecDeque::new(), cimd: HashMap::new() }) })
    }

    fn save(&self, inner: &Inner) {
        let data = serde_json::to_vec_pretty(&inner.saved).unwrap_or_default();
        if let Err(e) = private_write(&self.state_path, &data) {
            crate::log!("oauth: cannot write {}: {e}", self.state_path.display());
        }
    }

    fn jwk(&self) -> Jwk {
        Jwk { kid: Some(self.kid.clone()), alg: Some("ES256".into()), key: Key::Ec(self.key.public_key().as_ref().to_vec()) }
    }

    fn access_token(&self, issuer: &str, resource: &str, client_id: &str) -> String {
        let t = now();
        let header = json!({"alg": "ES256", "typ": "at+jwt", "kid": self.kid});
        let claims = json!({"iss": issuer, "aud": resource, "sub": "owner", "client_id": client_id, "scope": "mcp", "iat": t, "exp": t + ACCESS_LIFE, "jti": random_id("")});
        let msg = format!("{}.{}", base64(header.to_string().as_bytes(), true), base64(claims.to_string().as_bytes(), true));
        let sig = self.key.sign(&SystemRandom::new(), msg.as_bytes()).expect("signing failed");
        format!("{msg}.{}", base64(sig.as_ref(), true))
    }
}

static AUTHZ: OnceLock<Result<Authz, String>> = OnceLock::new();

fn authz(app: &App) -> Result<&'static Authz, String> {
    AUTHZ
        .get_or_init(|| {
            let dir = app.cfg_path.parent().filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
            Authz::open(&dir)
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Check an access token of an `auth = "login"` endpoint.
pub fn verify(app: &App, cfg: &OAuthCfg, token: &str) -> Result<u64, Refusal> {
    let a = authz(app).map_err(|_| Refusal::Invalid)?;
    let t = jwt::parse(cfg, token)?;
    jwt::check(cfg, &t, &[a.jwk()], now()).unwrap_or(Err(Refusal::Invalid))
}

// ───────────────────────────── checks ─────────────────────────────

/// A redirect URI that a client may register: HTTPS, HTTP to this computer, or a private
/// scheme of an app (RFC 8252). Never a fragment.
fn redirect_ok(u: &str) -> bool {
    if u.len() > 2000 || u.contains('#') || u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((scheme, rest)) = u.split_once(':') else { return false };
    let scheme = scheme.to_ascii_lowercase();
    if !scheme.bytes().next().is_some_and(|b| b.is_ascii_lowercase()) || !scheme.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-".contains(&b)) {
        return false;
    }
    match scheme.as_str() {
        "https" => rest.starts_with("//") && rest.len() > 2,
        "http" => crate::config::https_or_loopback(u),
        "javascript" | "data" | "file" | "vbscript" | "blob" | "about" | "ws" | "wss" => false,
        _ => !rest.is_empty(),
    }
}

/// A Client ID Metadata Document URL: HTTPS with a path, and not an address of a private
/// network (the gateway must not be a way to reach those).
fn cimd_url_ok(u: &str) -> bool {
    let Some(rest) = u.strip_prefix("https://") else { return false };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h).to_ascii_lowercase();
    !path.is_empty() && u.len() <= 2000 && !host.is_empty() && host != "localhost" && !host.ends_with(".localhost") && !host.ends_with(".local") && !host.starts_with('[') && host.parse::<std::net::Ipv4Addr>().is_err() && !u.contains('#')
}

fn pkce_ok(verifier: &str, challenge: &str) -> bool {
    (43..=128).contains(&verifier.len()) && verifier.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b)) && base64(&sha256(verifier.as_bytes()), true) == challenge
}

/// The `auth = "login"` endpoint whose resource is `resource`.
fn endpoint_of(app: &App, resource: &str) -> Option<(String, OAuthCfg)> {
    let r = resource.trim_end_matches('/');
    let state = app.state();
    state.endpoints.values().find_map(|e| e.cfg.oauth.as_ref().filter(|o| o.local && o.resource.eq_ignore_ascii_case(r)).map(|o| (e.name.clone(), o.clone())))
}

// ───────────────────────────── HTTP helpers ─────────────────────────────

pub fn form(s: &str) -> HashMap<String, String> {
    let dec = |x: &str| {
        let b = x.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'+' => out.push(b' '),
                b'%' if i + 2 < b.len() => {
                    match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                        Ok(v) => {
                            out.push(v);
                            i += 2;
                        }
                        Err(_) => out.push(b'%'),
                    }
                }
                c => out.push(c),
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let mut m = HashMap::new();
    for pair in s.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        // A parameter that is sent two times is refused (RFC 6749, section 3.1).
        let k = dec(k);
        if m.contains_key(&k) {
            m.insert(k, "\u{0}duplicate".into());
        } else {
            m.insert(k, dec(v));
        }
    }
    m
}

fn pct(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn resp(status: u16, ctype: &'static str, body: impl Into<Bytes>) -> Resp {
    let mut r = Response::new(crate::server::Body::Full(Some(body.into())));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let h = r.headers_mut();
    h.insert("content-type", HeaderValue::from_static(ctype));
    h.insert("cache-control", HeaderValue::from_static("no-store"));
    r
}

fn json_resp(status: u16, v: Value) -> Resp {
    let mut r = resp(status, "application/json", v.to_string());
    r.headers_mut().insert("access-control-allow-origin", HeaderValue::from_static("*"));
    r
}

fn oauth_error(status: u16, code: &str, text: &str) -> Resp {
    json_resp(status, json!({"error": code, "error_description": text}))
}

fn redirect(to: &str) -> Resp {
    let mut r = resp(302, "text/plain", "");
    match HeaderValue::from_str(to) {
        Ok(v) => {
            r.headers_mut().insert("location", v);
            r
        }
        Err(_) => page(400, "Error", "<p>The redirect address is not valid.</p>"),
    }
}

fn with_params(uri: &str, params: &[(&str, &str)]) -> String {
    let q = params.iter().map(|(k, v)| format!("{k}={}", pct(v))).collect::<Vec<_>>().join("&");
    format!("{uri}{}{q}", if uri.contains('?') { "&" } else { "?" })
}

fn page(status: u16, title: &str, body: &str) -> Resp {
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{t}</title><style>\
body{{font:16px/1.5 system-ui,sans-serif;background:#f4f3ef;color:#1d1d1b;margin:0;display:grid;place-items:center;min-height:100vh}}\
main{{background:#fff;border:1px solid #d9d6cc;border-radius:12px;padding:28px 32px;max-width:420px;width:calc(100% - 48px)}}\
h1{{font-size:20px;margin:0 0 16px}}p{{margin:0 0 12px}}code{{background:#f4f3ef;padding:1px 6px;border-radius:4px;word-break:break-all}}\
.warn{{color:#8a5a00;font-size:14px}}.err{{color:#a12a1a}}label{{display:block;font-size:14px;margin:16px 0 6px}}\
input[type=password]{{width:100%;box-sizing:border-box;padding:10px 12px;font:inherit;border:1px solid #bdb9ad;border-radius:8px}}\
.row{{display:flex;gap:12px;margin-top:20px}}button{{flex:1;padding:10px;font:inherit;border-radius:8px;border:1px solid #1d1d1b;cursor:pointer}}\
button.yes{{background:#1d1d1b;color:#fff}}button.no{{background:#fff}}</style></head><body><main><h1>{t}</h1>{body}</main></body></html>",
        t = html_escape(title)
    );
    let mut r = resp(status, "text/html; charset=utf-8", html);
    let h = r.headers_mut();
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("content-security-policy", HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    r
}

fn host_of(uri: &str) -> String {
    uri.split_once("://").map(|(_, r)| r.split(['/', '?']).next().unwrap_or(r).to_string()).unwrap_or_else(|| uri.split(':').next().unwrap_or(uri).to_string() + ":")
}

// ───────────────────────────── handlers ─────────────────────────────

pub fn is_path(path: &str) -> bool {
    path == "/.well-known/oauth-authorization-server" || path.starts_with("/oauth/")
}

pub async fn handle(app: &App, req: Request<Incoming>) -> Resp {
    let Some(issuer) = app.state().cfg.public_url.clone().filter(|_| app.state().cfg.login.is_some()) else { return resp(404, "text/plain", "not found\n") };
    let a = match authz(app) {
        Ok(a) => a,
        Err(e) => {
            crate::log!("oauth: {e}");
            return resp(500, "text/plain", "the login is not available; see the log of the gateway\n");
        }
    };
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let method = req.method().clone();
    let ctype = req.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    let body = match Limited::new(req.into_body(), 64 * 1024).collect().await {
        Ok(b) => String::from_utf8_lossy(&b.to_bytes()).into_owned(),
        Err(_) => return oauth_error(413, "invalid_request", "the request is too large"),
    };
    match (method, path.as_str()) {
        (Method::GET, "/.well-known/oauth-authorization-server") => json_resp(
            200,
            json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/oauth/authorize"),
                "token_endpoint": format!("{issuer}/oauth/token"),
                "registration_endpoint": format!("{issuer}/oauth/register"),
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"],
                "scopes_supported": ["mcp"],
                "client_id_metadata_document_supported": true,
                "authorization_response_iss_parameter_supported": true,
            }),
        ),
        (Method::POST, "/oauth/register") => register(a, &body),
        (Method::GET, "/oauth/authorize") => authorize_page(app, a, &form(&query)).await,
        (Method::POST, "/oauth/authorize") if ctype.starts_with("application/x-www-form-urlencoded") => authorize_answer(app, a, &issuer, &form(&body)).await,
        (Method::POST, "/oauth/token") if ctype.starts_with("application/x-www-form-urlencoded") => token(app, a, &issuer, &form(&body)),
        (Method::POST, "/oauth/authorize" | "/oauth/token") => oauth_error(400, "invalid_request", "the body must be application/x-www-form-urlencoded"),
        _ => resp(404, "text/plain", "not found\n"),
    }
}

/// Dynamic Client Registration (RFC 7591). Only public clients with PKCE.
fn register(a: &Authz, body: &str) -> Resp {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return oauth_error(400, "invalid_client_metadata", "the body is not JSON") };
    let uris: Vec<String> = v.get("redirect_uris").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    if uris.is_empty() || uris.len() > 10 || !uris.iter().all(|u| redirect_ok(u)) {
        return oauth_error(400, "invalid_redirect_uri", "give 1 to 10 redirect_uris: https, http to localhost, or a private app scheme");
    }
    if v.get("token_endpoint_auth_method").and_then(Value::as_str).is_some_and(|m| m != "none") {
        return oauth_error(400, "invalid_client_metadata", "only public clients (token_endpoint_auth_method none) are supported");
    }
    let name: String = v.get("client_name").and_then(Value::as_str).unwrap_or("A client with no name").chars().filter(|c| !c.is_control()).take(100).collect();
    let id = random_id("pcc_");
    let client = Client { name: name.clone(), redirect_uris: uris.clone(), created: now() };
    let mut inner = a.inner.lock().unwrap();
    if inner.saved.clients.len() >= MAX_CLIENTS {
        // Remove the oldest client that has no refresh token.
        let used: std::collections::HashSet<String> = inner.saved.refresh.values().map(|r| r.client_id.clone()).collect();
        if let Some(old) = inner.saved.clients.iter().filter(|(k, _)| !used.contains(*k)).min_by_key(|(_, c)| c.created).map(|(k, _)| k.clone()) {
            inner.saved.clients.remove(&old);
        } else {
            return oauth_error(400, "invalid_client_metadata", "too many clients");
        }
    }
    inner.saved.clients.insert(id.clone(), client);
    a.save(&inner);
    json_resp(201, json!({"client_id": id, "client_name": name, "redirect_uris": uris, "token_endpoint_auth_method": "none", "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"], "client_id_issued_at": now()}))
}

/// The client of `client_id`: a registered one, or a Client ID Metadata Document.
async fn client(a: &Authz, client_id: &str) -> Result<(Client, bool), String> {
    if !client_id.starts_with("https://") {
        return a.inner.lock().unwrap().saved.clients.get(client_id).cloned().map(|c| (c, false)).ok_or_else(|| "this client is not registered. Connect the client again".into());
    }
    if !cimd_url_ok(client_id) {
        return Err("the client_id URL is not permitted".into());
    }
    if let Some((c, t)) = a.inner.lock().unwrap().cimd.get(client_id)
        && t.elapsed() < Duration::from_secs(600)
    {
        return Ok((c.clone(), true));
    }
    let doc = jwt::get(client_id).await.map_err(|e| format!("cannot get the client metadata: {e}"))?;
    let v: Value = serde_json::from_slice(&doc).map_err(|_| "the client metadata is not JSON".to_string())?;
    if v.get("client_id").and_then(Value::as_str) != Some(client_id) {
        return Err("the client metadata has another client_id".into());
    }
    let uris: Vec<String> = v.get("redirect_uris").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    if uris.is_empty() || !uris.iter().all(|u| redirect_ok(u)) {
        return Err("the client metadata has no valid redirect_uris".into());
    }
    let name: String = v.get("client_name").and_then(Value::as_str).ok_or("the client metadata has no client_name")?.chars().filter(|c| !c.is_control()).take(100).collect();
    let c = Client { name, redirect_uris: uris, created: now() };
    let mut inner = a.inner.lock().unwrap();
    if inner.cimd.len() > 200 {
        inner.cimd.clear();
    }
    inner.cimd.insert(client_id.to_string(), (c.clone(), Instant::now()));
    Ok((c, true))
}

fn login_form(tx: &str, client_name: &str, verified: Option<&str>, endpoint: &str, redirect: &str, error: Option<&str>) -> String {
    let who = match verified {
        Some(host) => format!("<p><b>{}</b> (from <code>{}</code>) wants to use the endpoint <code>{}</code>.</p>", html_escape(client_name), html_escape(host), html_escape(endpoint)),
        None => format!("<p><b>{}</b> wants to use the endpoint <code>{}</code>.</p><p class=\"warn\">The client gave this name itself. The gateway did not check it.</p>", html_escape(client_name), html_escape(endpoint)),
    };
    let err = error.map(|e| format!("<p class=\"err\">{}</p>", html_escape(e))).unwrap_or_default();
    format!(
        "{who}<p>After the login, your browser goes to <code>{}</code>.</p>{err}<form method=\"post\" action=\"/oauth/authorize\"><input type=\"hidden\" name=\"tx\" value=\"{}\"><label for=\"pw\">Password of the gateway</label><input id=\"pw\" type=\"password\" name=\"password\" autocomplete=\"current-password\" autofocus><div class=\"row\"><button class=\"no\" name=\"action\" value=\"deny\">Deny</button><button class=\"yes\" name=\"action\" value=\"allow\">Allow</button></div></form>",
        html_escape(&host_of(redirect)),
        html_escape(tx)
    )
}

async fn authorize_page(app: &App, a: &Authz, q: &HashMap<String, String>) -> Resp {
    let get = |k: &str| q.get(k).map(String::as_str).filter(|v| !v.contains('\0'));
    let Some(client_id) = get("client_id") else { return page(400, "Error", "<p>The request has no <code>client_id</code>.</p>") };
    let (c, verified) = match client(a, client_id).await {
        Ok(c) => c,
        Err(e) => return page(400, "Error", &format!("<p>{}</p>", html_escape(&e))),
    };
    // The redirect URI is checked before any redirect: an error with a URI that is not
    // registered is shown here, never sent there.
    let redirect_uri = match get("redirect_uri") {
        Some(r) if c.redirect_uris.iter().any(|u| u == r) => r.to_string(),
        None if c.redirect_uris.len() == 1 => c.redirect_uris[0].clone(),
        _ => return page(400, "Error", "<p>The <code>redirect_uri</code> is not one of the client.</p>"),
    };
    let state = get("state").map(str::to_string);
    let fail = |code: &str, text: &str| {
        let mut p = vec![("error", code), ("error_description", text)];
        if let Some(s) = &state {
            p.push(("state", s));
        }
        redirect(&with_params(&redirect_uri, &p))
    };
    if get("response_type") != Some("code") {
        return fail("unsupported_response_type", "only response_type=code is supported");
    }
    let Some(challenge) = get("code_challenge").filter(|c| c.len() == 43 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')) else { return fail("invalid_request", "PKCE is necessary: code_challenge with code_challenge_method=S256") };
    if get("code_challenge_method") != Some("S256") {
        return fail("invalid_request", "only code_challenge_method=S256 is supported");
    }
    let Some((endpoint, o)) = get("resource").and_then(|r| endpoint_of(app, r)) else { return fail("invalid_target", "the resource parameter must be the URL of an endpoint with auth = \"login\"") };
    let tx = random_id("");
    let mut inner = a.inner.lock().unwrap();
    inner.pending.retain(|_, p| p.created.elapsed() < PAGE_LIFE);
    if inner.pending.len() > 1000 {
        return page(503, "Busy", "<p>Too many open login pages. Try again in some minutes.</p>");
    }
    inner.pending.insert(tx.clone(), Pending { client_id: client_id.to_string(), redirect_uri: redirect_uri.clone(), challenge: challenge.to_string(), state, resource: o.resource, created: Instant::now() });
    drop(inner);
    let host = verified.then(|| host_of(client_id));
    page(200, "Log in to plugcode", &login_form(&tx, &c.name, host.as_deref(), &endpoint, &redirect_uri, None))
}

async fn authorize_answer(app: &App, a: &Authz, issuer: &str, f: &HashMap<String, String>) -> Resp {
    let tx = f.get("tx").cloned().unwrap_or_default();
    let (client_id, redirect_uri, state, resource) = {
        let mut inner = a.inner.lock().unwrap();
        inner.pending.retain(|_, p| p.created.elapsed() < PAGE_LIFE);
        let Some(p) = inner.pending.get(&tx) else { return page(400, "Error", "<p>This login page expired. Connect the client again.</p>") };
        (p.client_id.clone(), p.redirect_uri.clone(), p.state.clone(), p.resource.clone())
    };
    let back = |extra: &[(&str, &str)]| {
        let mut p: Vec<(&str, &str)> = extra.to_vec();
        if let Some(s) = &state {
            p.push(("state", s));
        }
        p.push(("iss", issuer));
        redirect(&with_params(&redirect_uri, &p))
    };
    if f.get("action").map(String::as_str) != Some("allow") {
        a.inner.lock().unwrap().pending.remove(&tx);
        return back(&[("error", "access_denied")]);
    }
    {
        let mut inner = a.inner.lock().unwrap();
        while inner.fails.front().is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
            inner.fails.pop_front();
        }
        if inner.fails.len() >= MAX_FAILS {
            return page(429, "Wait", "<p>Too many wrong passwords. Wait one minute, then try again.</p>");
        }
    }
    let given = f.get("password").cloned().unwrap_or_default();
    let stored = app.state().cfg.login.as_ref().map(|l| l.password.clone());
    let ok = tokio::task::spawn_blocking(move || stored.is_some_and(|s| password_ok(&s, &given))).await.unwrap_or(false);
    let mut inner = a.inner.lock().unwrap();
    if !ok {
        inner.fails.push_back(Instant::now());
        let name = inner.saved.clients.get(&client_id).map(|c| c.name.clone()).or_else(|| inner.cimd.get(&client_id).map(|c| c.0.name.clone())).unwrap_or_default();
        let host = client_id.starts_with("https://").then(|| host_of(&client_id));
        let endpoint = resource.rsplit('/').next().unwrap_or("").to_string();
        return page(401, "Log in to plugcode", &login_form(&tx, &name, host.as_deref(), &endpoint, &redirect_uri, Some("The password is wrong.")));
    }
    let Some(p) = inner.pending.remove(&tx) else { return page(400, "Error", "<p>This login page expired. Connect the client again.</p>") };
    let code = random_id("");
    inner.codes.retain(|_, c| c.created.elapsed() < CODE_LIFE);
    inner.codes.insert(code.clone(), Code { client_id: p.client_id, redirect_uri: p.redirect_uri, challenge: p.challenge, resource: p.resource, created: Instant::now() });
    drop(inner);
    back(&[("code", &code)])
}

fn token(app: &App, a: &Authz, issuer: &str, f: &HashMap<String, String>) -> Resp {
    let get = |k: &str| f.get(k).map(String::as_str).filter(|v| !v.contains('\0'));
    let Some(client_id) = get("client_id") else { return oauth_error(400, "invalid_request", "no client_id") };
    let resource_given = get("resource").map(|r| r.trim_end_matches('/').to_string());
    let (resource, client_id) = match get("grant_type") {
        Some("authorization_code") => {
            let (Some(code), Some(verifier)) = (get("code"), get("code_verifier")) else { return oauth_error(400, "invalid_request", "code and code_verifier are necessary") };
            // A code works one time, also when the request fails.
            let Some(c) = a.inner.lock().unwrap().codes.remove(code) else { return oauth_error(400, "invalid_grant", "the code is not valid") };
            if c.created.elapsed() >= CODE_LIFE || c.client_id != client_id || get("redirect_uri").is_some_and(|r| r != c.redirect_uri) || !pkce_ok(verifier, &c.challenge) {
                return oauth_error(400, "invalid_grant", "the code is not valid");
            }
            if resource_given.as_deref().is_some_and(|r| !r.eq_ignore_ascii_case(&c.resource)) {
                return oauth_error(400, "invalid_target", "the resource is not the one of the login");
            }
            (c.resource, c.client_id)
        }
        Some("refresh_token") => {
            let Some(rt) = get("refresh_token") else { return oauth_error(400, "invalid_request", "no refresh_token") };
            let mut inner = a.inner.lock().unwrap();
            let id = hex(&sha256(rt.as_bytes()));
            // A refresh token works one time: the answer has a new one.
            let Some(r) = inner.saved.refresh.remove(&id) else { return oauth_error(400, "invalid_grant", "the refresh token is not valid") };
            a.save(&inner);
            if r.expires <= now() || r.client_id != client_id {
                return oauth_error(400, "invalid_grant", "the refresh token is not valid");
            }
            if resource_given.as_deref().is_some_and(|x| !x.eq_ignore_ascii_case(&r.resource)) {
                return oauth_error(400, "invalid_target", "the resource is not the one of the login");
            }
            (r.resource, r.client_id)
        }
        _ => return oauth_error(400, "unsupported_grant_type", "use authorization_code or refresh_token"),
    };
    // The endpoint can be gone, or have another auth, since the login.
    if endpoint_of(app, &resource).is_none() {
        return oauth_error(400, "invalid_target", "the endpoint of this login does not exist now");
    }
    let access = a.access_token(issuer, &resource, &client_id);
    let refresh = random_id("pcr_");
    let mut inner = a.inner.lock().unwrap();
    let t = now();
    inner.saved.refresh.retain(|_, r| r.expires > t);
    inner.saved.refresh.insert(hex(&sha256(refresh.as_bytes())), Refresh { client_id, resource, expires: t + REFRESH_LIFE });
    a.save(&inner);
    json_resp(200, json!({"access_token": access, "token_type": "Bearer", "expires_in": ACCESS_LIFE, "refresh_token": refresh, "scope": "mcp"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_round_trip() {
        let h = hash_password("correct horse");
        assert!(password_format_ok(&h));
        assert!(password_ok(&h, "correct horse"));
        assert!(!password_ok(&h, "correct horsE"));
        assert!(!password_format_ok("plain text"));
        assert!(!password_format_ok("pbkdf2-sha256$1000$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"), "too few iterations");
    }

    #[test]
    fn redirect_rules() {
        for ok in ["https://claude.ai/api/mcp/auth_callback", "http://127.0.0.1:3000/cb", "http://localhost/cb", "cursor://anysphere.cursor-retrieval/oauth/callback", "com.example.app:/cb"] {
            assert!(redirect_ok(ok), "{ok}");
        }
        for bad in ["http://example.com/cb", "javascript:alert(1)", "data:text/html,x", "https://x/cb#frag", "https:", "file:///etc/passwd", "no-scheme", "https://a b"] {
            assert!(!redirect_ok(bad), "{bad}");
        }
    }

    #[test]
    fn cimd_url_rules() {
        assert!(cimd_url_ok("https://claude.ai/oauth/client.json"));
        for bad in ["http://claude.ai/c.json", "https://claude.ai", "https://localhost/c.json", "https://127.0.0.1/c.json", "https://10.0.0.1/c.json", "https://[::1]/c.json", "https://printer.local/c.json"] {
            assert!(!cimd_url_ok(bad), "{bad}");
        }
    }

    #[test]
    fn pkce_and_form() {
        let v = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert!(pkce_ok(v, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"), "RFC 7636, appendix B");
        assert!(!pkce_ok(v, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cN"));
        assert!(!pkce_ok("short", "x"));
        let f = form("a=1&b=x+y%2Fz&c=%zz&a=2");
        assert_eq!(f["b"], "x y/z");
        assert_eq!(f["c"], "%zz");
        assert!(f["a"].contains('\0'), "a parameter sent two times is marked");
        assert_eq!(pct("a b/é"), "a%20b%2F%C3%A9");
    }
}
