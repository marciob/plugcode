//! The check of the JWT access tokens of an endpoint with `auth = "jwt"` (RFC 9068).
//!
//! The gateway gets the public keys of the authorization server (JWKS) and keeps them for
//! one hour. A token with a key id that is not known makes the gateway get the keys again,
//! at most once in 30 s.

use crate::config::OAuthCfg;
use crate::util::unbase64;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Why a token is refused.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    /// 401: the token is not valid for this endpoint.
    Invalid,
    /// 403: the token is valid, but it does not have all the scopes of the endpoint.
    Scope,
}

#[derive(Clone, Debug)]
pub enum Key {
    Ec(Vec<u8>),
    Rsa { n: Vec<u8>, e: Vec<u8> },
    Ed(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct Jwk {
    pub kid: Option<String>,
    pub alg: Option<String>,
    pub key: Key,
}

/// The longest token that the gateway reads.
const MAX_TOKEN: usize = 16 * 1024;
/// Seconds of difference between clocks that the check accepts for `exp` and `nbf`.
const LEEWAY: u64 = 60;
const KEYS_LIFE: Duration = Duration::from_secs(3600);
const REFETCH_GAP: Duration = Duration::from_secs(30);

fn b64(part: &str) -> Option<Vec<u8>> {
    // Only the base64url alphabet, with no padding (RFC 7515, section 2).
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    unbase64(part)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn key_fits(k: &Jwk, alg: &str) -> bool {
    k.alg.as_deref().is_none_or(|a| a == alg)
        && matches!((&k.key, alg), (Key::Ec(_), "ES256") | (Key::Rsa { .. }, "RS256") | (Key::Ed(_), "EdDSA"))
}

fn sig_ok(key: &Key, msg: &[u8], sig: &[u8]) -> bool {
    match key {
        Key::Ec(point) => UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point).verify(msg, sig).is_ok(),
        Key::Rsa { n, e } => RsaPublicKeyComponents { n, e }.verify(&signature::RSA_PKCS1_2048_8192_SHA256, msg, sig).is_ok(),
        Key::Ed(x) => UnparsedPublicKey::new(&signature::ED25519, x).verify(msg, sig).is_ok(),
    }
}

/// The parts of a token that the check needs, before the keys are known.
pub struct Parsed<'a> {
    alg: String,
    kid: Option<String>,
    signed: &'a str,
    sig: Vec<u8>,
    claims: serde_json::Map<String, Value>,
}

pub fn parse<'a>(cfg: &OAuthCfg, token: &'a str) -> Result<Parsed<'a>, Refusal> {
    if token.len() > MAX_TOKEN {
        return Err(Refusal::Invalid);
    }
    let mut it = token.split('.');
    let (Some(h), Some(p), Some(s), None) = (it.next(), it.next(), it.next(), it.next()) else { return Err(Refusal::Invalid) };
    let header: serde_json::Map<String, Value> = b64(h).and_then(|b| serde_json::from_slice(&b).ok()).ok_or(Refusal::Invalid)?;
    let claims: serde_json::Map<String, Value> = b64(p).and_then(|b| serde_json::from_slice(&b).ok()).ok_or(Refusal::Invalid)?;
    let sig = b64(s).ok_or(Refusal::Invalid)?;
    // An extension that the gateway does not know must not be ignored (RFC 7515, 4.1.11).
    if header.contains_key("crit") {
        return Err(Refusal::Invalid);
    }
    let alg = header.get("alg").and_then(Value::as_str).filter(|a| matches!(*a, "ES256" | "RS256" | "EdDSA")).ok_or(Refusal::Invalid)?;
    if cfg.require_at_jwt {
        let typ = header.get("typ").and_then(Value::as_str).map(str::to_ascii_lowercase);
        if !matches!(typ.as_deref(), Some("at+jwt") | Some("application/at+jwt")) {
            return Err(Refusal::Invalid);
        }
    }
    let kid = header.get("kid").and_then(Value::as_str).map(str::to_string);
    Ok(Parsed { alg: alg.to_string(), kid, signed: &token[..h.len() + 1 + p.len()], sig, claims })
}

/// Check the signature with one of `keys`, then the claims. `None`: no key fits.
pub fn check(cfg: &OAuthCfg, t: &Parsed, keys: &[Jwk], now: u64) -> Option<Result<u64, Refusal>> {
    let mut fitting = keys.iter().filter(|k| key_fits(k, &t.alg) && (t.kid.is_none() || k.kid == t.kid)).peekable();
    fitting.peek()?;
    if !fitting.any(|k| sig_ok(&k.key, t.signed.as_bytes(), &t.sig)) {
        return Some(Err(Refusal::Invalid));
    }
    Some(claims_ok(cfg, &t.claims, now))
}

/// `Ok`: the time (`exp`, in seconds since 1970) when the token stops being valid.
fn claims_ok(cfg: &OAuthCfg, c: &serde_json::Map<String, Value>, now: u64) -> Result<u64, Refusal> {
    if c.get("iss").and_then(Value::as_str) != Some(cfg.issuer.as_str()) {
        return Err(Refusal::Invalid);
    }
    let aud_ok = match c.get("aud") {
        Some(Value::String(a)) => *a == cfg.audience,
        Some(Value::Array(a)) => a.iter().any(|x| x.as_str() == Some(cfg.audience.as_str())),
        _ => false,
    };
    if !aud_ok {
        return Err(Refusal::Invalid);
    }
    let exp = c.get("exp").and_then(Value::as_u64).ok_or(Refusal::Invalid)?;
    if now >= exp.saturating_add(LEEWAY) {
        return Err(Refusal::Invalid);
    }
    if let Some(nbf) = c.get("nbf") {
        if nbf.as_u64().is_none_or(|nbf| now.saturating_add(LEEWAY) < nbf) {
            return Err(Refusal::Invalid);
        }
    }
    // `scope` is a list with spaces (RFC 9068). Some servers send `scp`, an array.
    let have: Vec<&str> = match (c.get("scope"), c.get("scp")) {
        (Some(Value::String(s)), _) => s.split(' ').filter(|x| !x.is_empty()).collect(),
        (None, Some(Value::Array(a))) => a.iter().filter_map(Value::as_str).collect(),
        (None, Some(Value::String(s))) => s.split(' ').filter(|x| !x.is_empty()).collect(),
        _ => Vec::new(),
    };
    if !cfg.scopes.iter().all(|s| have.contains(&s.as_str())) {
        return Err(Refusal::Scope);
    }
    Ok(exp)
}

/// The keys of a JWKS document. Keys that the gateway cannot use are left out.
pub fn parse_jwks(doc: &[u8]) -> Option<Vec<Jwk>> {
    let v: Value = serde_json::from_slice(doc).ok()?;
    let keys = v.get("keys")?.as_array()?;
    let s = |k: &Value, f: &str| k.get(f).and_then(Value::as_str).map(str::to_string);
    let bytes = |k: &Value, f: &str| k.get(f).and_then(Value::as_str).and_then(b64);
    Some(
        keys.iter()
            .filter(|k| s(k, "use").is_none_or(|u| u == "sig"))
            .filter_map(|k| {
                let key = match (s(k, "kty").as_deref(), s(k, "crv").as_deref()) {
                    (Some("EC"), Some("P-256")) => {
                        let (x, y) = (bytes(k, "x")?, bytes(k, "y")?);
                        if x.len() != 32 || y.len() != 32 {
                            return None;
                        }
                        Key::Ec([&[4u8][..], &x, &y].concat())
                    }
                    (Some("RSA"), _) => {
                        let n = bytes(k, "n")?;
                        let n = n.iter().position(|b| *b != 0).map_or(Vec::new(), |i| n[i..].to_vec());
                        Key::Rsa { n, e: bytes(k, "e")? }
                    }
                    (Some("OKP"), Some("Ed25519")) => Key::Ed(bytes(k, "x")?),
                    _ => return None,
                };
                Some(Jwk { kid: s(k, "kid"), alg: s(k, "alg"), key })
            })
            .collect(),
    )
}

// ───────────────────────────── keys from the network ─────────────────────────────

#[derive(Default)]
struct Slot {
    keys: Option<(Arc<Vec<Jwk>>, Instant)>,
    last_try: Option<Instant>,
    /// The last fetch for a key id that was not known.
    last_forced: Option<Instant>,
}

fn slots() -> &'static Mutex<HashMap<String, Slot>> {
    static S: OnceLock<Mutex<HashMap<String, Slot>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

pub(crate) async fn get(url: &str) -> Result<Bytes, String> {
    let req = hyper::Request::get(url).header("accept", "application/json").body(Full::new(Bytes::new())).map_err(|e| e.to_string())?;
    let res = tokio::time::timeout(Duration::from_secs(10), crate::upstream::http_client().request(req)).await.map_err(|_| "no answer in 10 s".to_string())?.map_err(|e| e.to_string())?;
    if res.status() != 200 {
        return Err(format!("HTTP {}", res.status()));
    }
    Ok(Limited::new(res.into_body(), 1 << 20).collect().await.map_err(|e| e.to_string())?.to_bytes())
}

/// The addresses of the metadata of an issuer: RFC 8414 first, then OpenID Connect.
fn metadata_urls(issuer: &str) -> Vec<String> {
    let (scheme, rest) = issuer.split_once("://").unwrap_or(("https", issuer));
    let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
    let path = path.trim_end_matches('/');
    let insert = if path.is_empty() { String::new() } else { format!("/{path}") };
    vec![format!("{scheme}://{host}/.well-known/oauth-authorization-server{insert}"), format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'))]
}

async fn jwks_url(cfg: &OAuthCfg) -> Result<String, String> {
    if let Some(u) = &cfg.jwks_url {
        return Ok(u.clone());
    }
    let mut last = String::new();
    for url in metadata_urls(&cfg.issuer) {
        match get(&url).await.and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string())) {
            Ok(m) => {
                // The metadata must be of this issuer (RFC 8414, section 3.3).
                if m.get("issuer").and_then(Value::as_str) != Some(cfg.issuer.as_str()) {
                    last = format!("{url}: the issuer in the metadata is not {}", cfg.issuer);
                    continue;
                }
                let j = m.get("jwks_uri").and_then(Value::as_str).ok_or_else(|| format!("{url}: no jwks_uri"))?;
                if !crate::config::https_or_loopback(j) {
                    return Err(format!("{url}: jwks_uri is not https"));
                }
                return Ok(j.to_string());
            }
            Err(e) => last = format!("{url}: {e}"),
        }
    }
    Err(last)
}

async fn fetch(cfg: &OAuthCfg) -> Result<Vec<Jwk>, String> {
    let url = jwks_url(cfg).await?;
    let doc = get(&url).await.map_err(|e| format!("{url}: {e}"))?;
    parse_jwks(&doc).ok_or_else(|| format!("{url}: not a JWKS document"))
}

/// The keys of the issuer. `fresh`: a token has a key id that is not in the keys.
async fn keys(cfg: &OAuthCfg, fresh: bool) -> Option<Arc<Vec<Jwk>>> {
    let id = cfg.jwks_url.clone().unwrap_or_else(|| cfg.issuer.clone());
    let have = {
        let mut m = slots().lock().unwrap();
        let slot = m.entry(id.clone()).or_default();
        let have = slot.keys.clone();
        let young = have.as_ref().is_some_and(|(_, t)| t.elapsed() < KEYS_LIFE);
        if young && !fresh {
            return have.map(|(k, _)| k);
        }
        // Not more than one fetch in 30 s for a key id that is not known, and not more than
        // one in 30 s when the fetch fails: a client cannot make the gateway call the
        // authorization server for each request.
        let last = if young { slot.last_forced } else { slot.last_try };
        if last.is_some_and(|t| t.elapsed() < REFETCH_GAP) {
            return have.map(|(k, _)| k);
        }
        slot.last_try = Some(Instant::now());
        if young {
            slot.last_forced = slot.last_try;
        }
        have
    };
    match fetch(cfg).await {
        Ok(k) => {
            let k = Arc::new(k);
            slots().lock().unwrap().entry(id).or_default().keys = Some((k.clone(), Instant::now()));
            Some(k)
        }
        Err(e) => {
            crate::log!("jwt: cannot get the keys of {}: {e}", cfg.issuer);
            // Old keys are better than none while the authorization server is down.
            have.map(|(k, _)| k)
        }
    }
}

/// Check a bearer token for an endpoint. `Ok`: the `exp` of the token.
pub async fn verify(cfg: &OAuthCfg, token: &str) -> Result<u64, Refusal> {
    let t = parse(cfg, token)?;
    // The claims are checked before the keys are fetched: a token for another issuer does
    // not make the gateway call the network.
    if t.claims.get("iss").and_then(Value::as_str) != Some(cfg.issuer.as_str()) {
        return Err(Refusal::Invalid);
    }
    for fresh in [false, true] {
        let Some(keys) = keys(cfg, fresh).await else { continue };
        if let Some(r) = check(cfg, &t, &keys, now()) {
            return r;
        }
    }
    Err(Refusal::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::base64;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, Ed25519KeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

    fn cfg() -> OAuthCfg {
        OAuthCfg { resource: "https://g/mcp/e".into(), issuer: "https://as".into(), audience: "https://g/mcp/e".into(), scopes: vec!["mcp".into()], jwks_url: None, require_at_jwt: true, local: false }
    }

    fn enc(v: &Value) -> String {
        base64(v.to_string().as_bytes(), true)
    }

    struct Signer {
        ec: EcdsaKeyPair,
        ed: Ed25519KeyPair,
    }

    impl Signer {
        fn new() -> Self {
            let rng = SystemRandom::new();
            let p8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
            let ec = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, p8.as_ref(), &rng).unwrap();
            let ed = Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
            Signer { ec, ed }
        }
        fn keys(&self) -> Vec<Jwk> {
            vec![Jwk { kid: Some("ec".into()), alg: None, key: Key::Ec(self.ec.public_key().as_ref().to_vec()) }, Jwk { kid: Some("ed".into()), alg: Some("EdDSA".into()), key: Key::Ed(self.ed.public_key().as_ref().to_vec()) }]
        }
        fn sign(&self, header: Value, claims: Value) -> String {
            let msg = format!("{}.{}", enc(&header), enc(&claims));
            let sig = if header["alg"] == "EdDSA" { self.ed.sign(msg.as_bytes()).as_ref().to_vec() } else { self.ec.sign(&SystemRandom::new(), msg.as_bytes()).unwrap().as_ref().to_vec() };
            format!("{msg}.{}", base64(&sig, true))
        }
    }

    fn good_claims() -> Value {
        serde_json::json!({"iss": "https://as", "aud": "https://g/mcp/e", "exp": 2000, "scope": "other mcp"})
    }

    fn run(s: &Signer, header: Value, claims: Value) -> Result<(), Refusal> {
        let c = cfg();
        let tok = s.sign(header, claims);
        let t = parse(&c, &tok)?;
        check(&c, &t, &s.keys(), 1000).unwrap_or(Err(Refusal::Invalid)).map(|exp| assert_eq!(exp, 2000))
    }

    #[test]
    fn good_tokens_pass() {
        let s = Signer::new();
        let h = serde_json::json!({"alg": "ES256", "typ": "at+jwt", "kid": "ec"});
        assert_eq!(run(&s, h, good_claims()), Ok(()));
        let h = serde_json::json!({"alg": "EdDSA", "typ": "application/at+jwt", "kid": "ed"});
        assert_eq!(run(&s, h, good_claims()), Ok(()));
        let mut c = good_claims();
        c["aud"] = serde_json::json!(["x", "https://g/mcp/e"]);
        c.as_object_mut().unwrap().remove("scope");
        c["scp"] = serde_json::json!(["mcp"]);
        assert_eq!(run(&s, serde_json::json!({"alg": "ES256", "typ": "at+jwt"}), c), Ok(()), "no kid, aud array, scp");
    }

    #[test]
    fn bad_tokens_are_refused() {
        let s = Signer::new();
        let h = || serde_json::json!({"alg": "ES256", "typ": "at+jwt", "kid": "ec"});
        let with = |k: &str, v: Value| {
            let mut c = good_claims();
            if v.is_null() {
                c.as_object_mut().unwrap().remove(k);
            } else {
                c[k] = v;
            }
            c
        };
        let inv = Err(Refusal::Invalid);
        assert_eq!(run(&s, h(), with("aud", Value::Null)), inv, "no audience");
        assert_eq!(run(&s, h(), with("aud", "https://g/mcp/other".into())), inv, "another endpoint");
        assert_eq!(run(&s, h(), with("iss", "https://evil".into())), inv, "other issuer");
        assert_eq!(run(&s, h(), with("exp", 900.into())), inv, "expired");
        assert_eq!(run(&s, h(), with("exp", Value::Null)), inv, "no exp");
        assert_eq!(run(&s, h(), with("nbf", 1100.into())), inv, "not yet valid");
        assert_eq!(run(&s, h(), with("scope", "other".into())), Err(Refusal::Scope), "wrong scope");
        assert_eq!(run(&s, serde_json::json!({"alg": "ES256", "typ": "JWT", "kid": "ec"}), good_claims()), inv, "typ JWT");
        assert_eq!(run(&s, serde_json::json!({"alg": "ES256", "kid": "ec"}), good_claims()), inv, "no typ");
        assert_eq!(run(&s, serde_json::json!({"alg": "ES256", "typ": "at+jwt", "kid": "ec", "crit": ["x"]}), good_claims()), inv, "crit");
        assert_eq!(run(&s, serde_json::json!({"alg": "EdDSA", "typ": "at+jwt", "kid": "ec"}), good_claims()), inv, "alg of another key");
        let c = cfg();
        let tok = s.sign(h(), good_claims());
        let (hp, sig) = tok.rsplit_once('.').unwrap();
        let none = format!("{}.{}.", enc(&serde_json::json!({"alg": "none", "typ": "at+jwt"})), hp.split_once('.').unwrap().1);
        assert!(parse(&c, &none).is_err(), "alg none");
        let changed = format!("{}.{}.{sig}", hp.split_once('.').unwrap().0, enc(&with("aud", "https://g/mcp/e".into()).as_object().map(|o| { let mut o = o.clone(); o.insert("sub".into(), "x".into()); Value::Object(o) }).unwrap()));
        assert_eq!(check(&c, &parse(&c, &changed).unwrap(), &s.keys(), 1000), Some(Err(Refusal::Invalid)), "changed payload");
        let other = Signer::new();
        assert_eq!(check(&c, &parse(&c, &tok).unwrap(), &other.keys(), 1000), Some(Err(Refusal::Invalid)), "other key");
        assert_eq!(check(&c, &parse(&c, &tok).unwrap(), &[], 1000), None, "no key fits: get the keys again");
        assert!(parse(&c, "not-a-jwt").is_err());
        assert!(parse(&c, &format!("{tok}=")).is_err(), "padding");
        let mut loose = cfg();
        loose.require_at_jwt = false;
        let tok = s.sign(serde_json::json!({"alg": "ES256", "typ": "JWT", "kid": "ec"}), good_claims());
        assert_eq!(check(&loose, &parse(&loose, &tok).unwrap(), &s.keys(), 1000), Some(Ok(2000)), "require_at_jwt = false accepts typ JWT");
    }

    #[test]
    fn jwks_and_metadata_urls() {
        let k = parse_jwks(br#"{"keys":[{"kty":"EC","crv":"P-256","x":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","y":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","kid":"a"},{"kty":"RSA","n":"AAEC","e":"AQAB","use":"enc"},{"kty":"oct","k":"x"}]}"#).unwrap();
        assert_eq!(k.len(), 1, "only the EC key: the RSA key is for encryption, oct is not a public key");
        assert_eq!(metadata_urls("https://as.example.com"), vec!["https://as.example.com/.well-known/oauth-authorization-server", "https://as.example.com/.well-known/openid-configuration"]);
        assert_eq!(metadata_urls("https://as.example.com/tenant/"), vec!["https://as.example.com/.well-known/oauth-authorization-server/tenant", "https://as.example.com/tenant/.well-known/openid-configuration"]);
    }
}
