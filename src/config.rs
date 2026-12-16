//! The configuration file. One TOML file holds the origin servers and the endpoints.

use crate::util::{sha256, unhex32};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::SocketAddr;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    listen: Option<String>,
    public_url: Option<String>,
    cache_dir: Option<String>,
    #[serde(default)]
    allowed_origins: Vec<String>,
    max_body: Option<usize>,
    workers: Option<usize>,
    #[serde(default)]
    servers: BTreeMap<String, RawServer>,
    #[serde(default)]
    endpoints: BTreeMap<String, RawEndpoint>,
    login: Option<RawLogin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLogin {
    method: Option<String>,
    password: Option<String>,
}

/// `[login]`: how the owner logs in when a client connects to an `auth = "login"` endpoint.
#[derive(Clone, PartialEq, Debug)]
pub struct LoginCfg {
    /// `pbkdf2-sha256$<iterations>$<salt>$<hash>`, made by `plugcode passwd`.
    pub password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServer {
    command: Option<Vec<String>>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    #[serde(default)]
    inherit_env: bool,
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    timeout: Option<u64>,
    idle_stop: Option<u64>,
    refresh: Option<u64>,
    protocol: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEndpoint {
    servers: Vec<String>,
    token: Option<String>,
    token_sha256: Option<String>,
    auth: Option<String>,
    tools: Option<Vec<String>>,
    #[serde(default)]
    deny: Vec<String>,
    prefix: Option<bool>,
    #[serde(default)]
    url_token: bool,
    resources: Option<bool>,
    prompts: Option<bool>,
    issuer: Option<String>,
    audience: Option<String>,
    scopes: Option<Vec<String>>,
    jwks_url: Option<String>,
    require_at_jwt: Option<bool>,
}

/// `auth = "jwt"`: an external authorization server issues the tokens of the endpoint.
#[derive(Clone, PartialEq, Debug)]
pub struct OAuthCfg {
    /// The public URL of the endpoint. It is the `resource` of the Protected Resource Metadata.
    pub resource: String,
    pub issuer: String,
    /// The `aud` that a token must have. Default: `resource`.
    pub audience: String,
    pub scopes: Vec<String>,
    /// The address of the keys. Default: found in the metadata of the issuer.
    pub jwks_url: Option<String>,
    /// Accept only `typ` = `at+jwt` (RFC 9068). Some servers write `JWT`.
    pub require_at_jwt: bool,
    /// `auth = "login"`: the gateway itself issues the tokens, with its own key.
    pub local: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Kind {
    Stdio { command: Vec<String>, env: BTreeMap<String, String>, cwd: Option<String>, inherit_env: bool },
    Http { url: String, headers: BTreeMap<String, String> },
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Proto {
    Auto,
    Legacy,
    Modern,
}

#[derive(Clone, PartialEq, Debug)]
pub struct ServerCfg {
    pub kind: Kind,
    /// Seconds to wait for one answer.
    pub timeout: u64,
    /// Seconds without a call before a stdio server is stopped. 0 = never.
    pub idle_stop: u64,
    /// Seconds before the lists of a server are read again. 0 = only on a change notification.
    pub refresh: u64,
    pub protocol: Proto,
}

#[derive(Clone, PartialEq, Debug)]
pub struct EndpointCfg {
    pub servers: Vec<String>,
    /// SHA-256 of the bearer token. `None` with `auth = "none"` and with `auth = "jwt"`.
    pub token_hash: Option<[u8; 32]>,
    /// Set only with `auth = "jwt"`.
    pub oauth: Option<OAuthCfg>,
    /// Globs on `server__tool`. `None` = all tools of the servers.
    pub tools: Option<Vec<String>>,
    pub deny: Vec<String>,
    pub prefix: bool,
    pub url_token: bool,
    pub resources: bool,
    pub prompts: bool,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub listen: SocketAddr,
    /// The address where clients reach the gateway, for example through a tunnel.
    pub public_url: Option<String>,
    pub login: Option<LoginCfg>,
    pub cache_dir: Option<std::path::PathBuf>,
    pub allowed_origins: Vec<String>,
    pub max_body: usize,
    pub workers: usize,
    pub servers: BTreeMap<String, ServerCfg>,
    pub endpoints: BTreeMap<String, EndpointCfg>,
}

/// Worker threads when the file does not say. `workers = 0` means one per CPU core.
const DEFAULT_WORKERS: usize = 1;

fn name_ok(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && !s.contains("__")
}

/// Replace `${VAR}` with the value of the environment variable.
fn expand(s: &str, what: &str) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let end = rest[i..].find('}').ok_or_else(|| format!("{what}: \"${{\" has no \"}}\""))?;
        let var = &rest[i + 2..i + end];
        out.push_str(&std::env::var(var).map_err(|_| format!("{what}: the environment variable {var} is not set"))?);
        rest = &rest[i + end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// HTTPS, or HTTP to this computer (for tests and for a local authorization server).
pub(crate) fn https_or_loopback(u: &str) -> bool {
    if u.starts_with("https://") && u.len() > 8 {
        return true;
    }
    let Some(rest) = u.strip_prefix("http://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(h, _)| h);
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

fn home(p: &str) -> std::path::PathBuf {
    match p.strip_prefix("~/") {
        Some(r) => std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(r),
        None => p.into(),
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        let raw: RawConfig = toml::from_str(text).map_err(|e| e.to_string())?;
        let listen: SocketAddr = raw.listen.as_deref().unwrap_or("127.0.0.1:8808").parse().map_err(|_| "listen: write an address such as \"127.0.0.1:8808\"".to_string())?;
        let public_url = match raw.public_url {
            None => None,
            Some(u) => {
                let u = u.trim_end_matches('/').to_string();
                if !https_or_loopback(&u) {
                    return Err("public_url must start with https:// (http:// only for localhost or 127.0.0.1)".into());
                }
                Some(u)
            }
        };
        let login = match raw.login {
            None => None,
            Some(l) => {
                match l.method.as_deref() {
                    None | Some("password") => {}
                    Some(m) => return Err(format!("login: method \"{m}\" is not available. Use \"password\"")),
                }
                let password = l.password.ok_or("login: no password. Run `plugcode passwd` and copy its line here")?;
                if !crate::authz::password_format_ok(&password) {
                    return Err("login: password is not a hash of `plugcode passwd`".into());
                }
                if public_url.is_none() {
                    return Err("login needs public_url at the top of the file".into());
                }
                Some(LoginCfg { password })
            }
        };
        let mut servers = BTreeMap::new();
        for (name, s) in raw.servers {
            let w = format!("servers.{name}");
            if !name_ok(&name, 32) {
                return Err(format!("{w}: a server name has 1 to 32 characters from a-z, A-Z, 0-9, \"-\" and \"_\", and no \"__\""));
            }
            let kind = match (s.command, s.url) {
                (Some(command), None) => {
                    if command.is_empty() {
                        return Err(format!("{w}: command is empty"));
                    }
                    if !s.headers.is_empty() {
                        return Err(format!("{w}: headers apply only to a server with a url"));
                    }
                    let command = command.iter().map(|a| expand(a, &w)).collect::<Result<_, _>>()?;
                    let env = s.env.iter().map(|(k, v)| Ok((k.clone(), expand(v, &w)?))).collect::<Result<_, String>>()?;
                    Kind::Stdio { command, env, cwd: s.cwd, inherit_env: s.inherit_env }
                }
                (None, Some(url)) => {
                    let url = expand(&url, &w)?;
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(format!("{w}: url must start with http:// or https://"));
                    }
                    if !s.env.is_empty() || s.cwd.is_some() || s.inherit_env {
                        return Err(format!("{w}: env, cwd and inherit_env apply only to a server with a command"));
                    }
                    let headers = s.headers.iter().map(|(k, v)| Ok((k.to_ascii_lowercase(), expand(v, &w)?))).collect::<Result<_, String>>()?;
                    Kind::Http { url, headers }
                }
                _ => return Err(format!("{w}: give one of command (a local server) or url (a remote server)")),
            };
            let protocol = match s.protocol.as_deref() {
                None | Some("auto") => Proto::Auto,
                Some("legacy") => Proto::Legacy,
                Some("modern") => Proto::Modern,
                Some(o) => return Err(format!("{w}: protocol \"{o}\" is not one of auto, legacy, modern")),
            };
            let is_http = matches!(kind, Kind::Http { .. });
            servers.insert(name, ServerCfg { kind, timeout: s.timeout.unwrap_or(300).max(1), idle_stop: s.idle_stop.unwrap_or(0), refresh: s.refresh.unwrap_or(if is_http { 300 } else { 0 }), protocol });
        }
        let mut endpoints = BTreeMap::new();
        for (name, e) in raw.endpoints {
            let w = format!("endpoints.{name}");
            if !name_ok(&name, 64) {
                return Err(format!("{w}: an endpoint name has 1 to 64 characters from a-z, A-Z, 0-9, \"-\" and \"_\", and no \"__\""));
            }
            if e.servers.is_empty() {
                return Err(format!("{w}: servers is empty; an endpoint that shows nothing has no use"));
            }
            for s in &e.servers {
                if !servers.contains_key(s) {
                    return Err(format!("{w}: the server \"{s}\" is not in [servers]"));
                }
            }
            let jwt = e.auth.as_deref() == Some("jwt");
            let local = e.auth.as_deref() == Some("login");
            if !jwt && (e.issuer.is_some() || e.audience.is_some() || e.scopes.is_some() || e.jwks_url.is_some() || e.require_at_jwt.is_some()) {
                return Err(format!("{w}: issuer, audience, scopes, jwks_url and require_at_jwt apply only with auth = \"jwt\""));
            }
            let oauth = if local {
                if e.token.is_some() || e.token_sha256.is_some() || e.url_token {
                    return Err(format!("{w}: auth = \"login\" takes no token"));
                }
                if login.is_none() {
                    return Err(format!("{w}: auth = \"login\" needs a [login] section. Run `plugcode passwd`"));
                }
                let base = public_url.as_deref().ok_or_else(|| format!("{w}: auth = \"login\" needs public_url at the top of the file"))?;
                let resource = format!("{base}/mcp/{name}");
                Some(OAuthCfg { audience: resource.clone(), resource, issuer: base.to_string(), scopes: Vec::new(), jwks_url: None, require_at_jwt: true, local: true })
            } else if jwt {
                if e.token.is_some() || e.token_sha256.is_some() {
                    return Err(format!("{w}: give only one of token, token_sha256 or auth = \"jwt\""));
                }
                if e.url_token {
                    return Err(format!("{w}: url_token needs a token"));
                }
                let base = public_url.as_deref().ok_or_else(|| format!("{w}: auth = \"jwt\" needs public_url at the top of the file"))?;
                let issuer = e.issuer.ok_or_else(|| format!("{w}: auth = \"jwt\" needs issuer, the URL of the authorization server"))?;
                if !https_or_loopback(&issuer) {
                    return Err(format!("{w}: issuer must start with https:// (http:// only for localhost or 127.0.0.1)"));
                }
                if let Some(j) = &e.jwks_url
                    && !https_or_loopback(j)
                {
                    return Err(format!("{w}: jwks_url must start with https:// (http:// only for localhost or 127.0.0.1)"));
                }
                // A scope is one word of printable characters (RFC 6749, section 3.3).
                if e.scopes.iter().flatten().any(|s| s.is_empty() || !s.bytes().all(|b| (0x21..=0x7e).contains(&b) && b != b'"' && b != b'\\')) {
                    return Err(format!("{w}: a scope is one word, with no space, quote or backslash"));
                }
                let resource = format!("{base}/mcp/{name}");
                Some(OAuthCfg { audience: e.audience.unwrap_or_else(|| resource.clone()), resource, issuer, scopes: e.scopes.unwrap_or_default(), jwks_url: e.jwks_url, require_at_jwt: e.require_at_jwt.unwrap_or(true), local: false })
            } else {
                None
            };
            let token_hash = match (e.token, e.token_sha256, e.auth.as_deref()) {
                (None, None, Some("jwt" | "login")) => None,
                (Some(t), None, None) => {
                    let t = expand(&t, &w)?;
                    if t.len() < 24 {
                        return Err(format!("{w}: the token is shorter than 24 characters; make one with `plugcode token`"));
                    }
                    Some(sha256(t.as_bytes()))
                }
                (None, Some(h), None) => Some(unhex32(&h).ok_or_else(|| format!("{w}: token_sha256 must be 64 hexadecimal characters"))?),
                (None, None, Some("none")) => {
                    if !listen.ip().is_loopback() {
                        return Err(format!("{w}: auth = \"none\" is permitted only when listen is a loopback address"));
                    }
                    if e.url_token {
                        return Err(format!("{w}: url_token needs a token"));
                    }
                    None
                }
                (None, None, None) => return Err(format!("{w}: no token. Run `plugcode token`, then set token_sha256. An endpoint without a token is refused")),
                (None, None, Some(a)) => return Err(format!("{w}: auth \"{a}\" is not one of none, jwt, login")),
                _ => return Err(format!("{w}: give only one of token, token_sha256 or auth = \"none\"")),
            };
            let open = e.tools.is_none() && e.deny.is_empty();
            endpoints.insert(name, EndpointCfg { servers: e.servers, token_hash, oauth, tools: e.tools, deny: e.deny, prefix: e.prefix.unwrap_or(true), url_token: e.url_token, resources: e.resources.unwrap_or(open), prompts: e.prompts.unwrap_or(open) });
        }
        let cache_dir = match raw.cache_dir.as_deref() {
            Some("") | Some("off") => None,
            Some(d) => Some(home(d)),
            None => std::env::var("HOME").ok().map(|h| std::path::PathBuf::from(h).join(".cache/plugcode")),
        };
        Ok(Config { listen, public_url, login, cache_dir, allowed_origins: raw.allowed_origins, max_body: raw.max_body.unwrap_or(4 << 20), workers: match raw.workers { Some(0) => std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1), Some(n) => n.min(256), None => DEFAULT_WORKERS }, servers, endpoints })
    }

    pub fn load(path: &std::path::Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Config::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "[servers.a]\ncommand = [\"x\"]\n[servers.b]\nurl = \"http://127.0.0.1:1/mcp\"\n";

    #[test]
    fn endpoint_without_token_is_refused() {
        let e = Config::parse(&format!("{BASE}[endpoints.e]\nservers = [\"a\"]\n")).unwrap_err();
        assert!(e.contains("no token"), "{e}");
    }

    #[test]
    fn auth_none_needs_loopback() {
        let cfg = format!("listen = \"0.0.0.0:1\"\n{BASE}[endpoints.e]\nservers = [\"a\"]\nauth = \"none\"\n");
        assert!(Config::parse(&cfg).unwrap_err().contains("loopback"));
        let cfg = format!("{BASE}[endpoints.e]\nservers = [\"a\"]\nauth = \"none\"\n");
        assert!(Config::parse(&cfg).unwrap().endpoints["e"].token_hash.is_none());
    }

    #[test]
    fn unknown_server_and_unknown_key_are_refused() {
        assert!(Config::parse(&format!("{BASE}[endpoints.e]\nservers = [\"zz\"]\nauth = \"none\"\n")).unwrap_err().contains("not in [servers]"));
        assert!(Config::parse(&format!("{BASE}[endpoints.e]\nservers = [\"a\"]\nauth = \"none\"\ntypo = 1\n")).is_err());
        assert!(Config::parse("[servers.a__b]\ncommand=[\"x\"]\n").is_err());
        assert!(Config::parse("[servers.a]\ncommand=[\"x\"]\nurl=\"http://x\"\n").is_err());
    }

    #[test]
    fn jwt_endpoint() {
        let ep = "[endpoints.e]\nservers = [\"a\"]\nauth = \"jwt\"\nissuer = \"https://login.example.com\"\n";
        assert!(Config::parse(&format!("{BASE}{ep}")).unwrap_err().contains("public_url"));
        let c = Config::parse(&format!("public_url = \"https://mcp.example.com/\"\n{BASE}{ep}")).unwrap();
        let e = &c.endpoints["e"];
        assert!(e.token_hash.is_none());
        let o = e.oauth.as_ref().unwrap();
        assert_eq!(o.resource, "https://mcp.example.com/mcp/e");
        assert_eq!(o.audience, o.resource);
        let pu = "public_url = \"https://mcp.example.com\"\n";
        assert!(Config::parse(&format!("{pu}{BASE}[endpoints.e]\nservers = [\"a\"]\nauth = \"jwt\"\n")).unwrap_err().contains("issuer"));
        assert!(Config::parse(&format!("{pu}{BASE}{ep}token = \"0123456789abcdef01234567\"\n")).is_err());
        assert!(Config::parse(&format!("{pu}{BASE}{ep}url_token = true\n")).is_err());
        assert!(Config::parse(&format!("{pu}{BASE}[endpoints.e]\nservers = [\"a\"]\nauth = \"jwt\"\nissuer = \"http://login.example.com\"\n")).is_err());
        assert!(Config::parse(&format!("{pu}{BASE}[endpoints.e]\nservers = [\"a\"]\ntoken = \"0123456789abcdef01234567\"\nissuer = \"https://x\"\n")).is_err());
        assert!(Config::parse(&format!("public_url = \"http://example.com\"\n{BASE}{ep}")).is_err());
        assert!(Config::parse(&format!("{BASE}[endpoints.e]\nservers = [\"a\"]\nauth = \"magic\"\n")).is_err());
    }

    #[test]
    fn defaults_are_closed() {
        let c = Config::parse(&format!("{BASE}[endpoints.e]\nservers = [\"a\"]\ntools = [\"a__x\"]\ntoken = \"0123456789abcdef01234567\"\n")).unwrap();
        assert!(c.listen.ip().is_loopback());
        let e = &c.endpoints["e"];
        assert!(!e.resources && !e.prompts && e.prefix && !e.url_token);
        assert_eq!(e.token_hash.unwrap(), sha256(b"0123456789abcdef01234567"));
        assert!(Config::parse(&format!("{BASE}[endpoints.e]\nservers = [\"a\"]\ntoken = \"short\"\n")).is_err());
    }
}
