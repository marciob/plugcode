//! Small helpers: raw JSON handling, encodings, errors, logging.

use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};

pub const MODERN: &str = "2026-07-28";
pub const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub static LOG_LEVEL: AtomicU8 = AtomicU8::new(1);

#[macro_export]
macro_rules! log {
    ($($a:tt)*) => { if $crate::util::LOG_LEVEL.load(std::sync::atomic::Ordering::Relaxed) >= 1 { eprintln!("plugcode: {}", format_args!($($a)*)); } };
}
#[macro_export]
macro_rules! debug {
    ($($a:tt)*) => { if $crate::util::LOG_LEVEL.load(std::sync::atomic::Ordering::Relaxed) >= 2 { eprintln!("plugcode: debug: {}", format_args!($($a)*)); } };
}

pub fn set_log_level(l: u8) {
    LOG_LEVEL.store(l, Ordering::Relaxed);
}

/// A JSON-RPC message with every part borrowed from the input.
#[derive(Deserialize)]
pub struct Msg<'a> {
    #[serde(borrow, default)]
    pub id: Option<&'a RawValue>,
    #[serde(borrow, default)]
    pub method: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    pub params: Option<&'a RawValue>,
    #[serde(borrow, default)]
    pub result: Option<&'a RawValue>,
    #[serde(borrow, default)]
    pub error: Option<&'a RawValue>,
}

/// Make JSON text safe for a transport where one line is one message (stdio). In correct
/// JSON, a raw line break can only be white space between tokens; inside a string it is
/// always written as an escape. So each raw CR and LF becomes a space. Without this, a
/// request body with a line break in it would arrive at a local server as two messages.
pub fn one_line(mut text: String) -> String {
    if text.bytes().any(|b| b == b'\n' || b == b'\r') {
        // CR, LF and the space are one byte each in UTF-8, and they are never a part of a
        // longer character.
        for b in unsafe { text.as_bytes_mut() } {
            if *b == b'\n' || *b == b'\r' {
                *b = b' ';
            }
        }
    }
    text
}

/// Parse one JSON-RPC message. Only a JSON object is a message: serde would also read an
/// array as the fields in order, and that is not JSON-RPC.
pub fn parse_msg(text: &str) -> Option<Msg<'_>> {
    if !text.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(text).ok()
}

/// A JSON-RPC error. `raw` holds an error object that came from an origin server;
/// the gateway returns it unchanged.
#[derive(Debug, Clone)]
pub struct RpcErr {
    pub code: i64,
    pub message: String,
    pub data: Option<String>,
    pub raw: Option<String>,
    pub http: u16,
}

impl RpcErr {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcErr { code, message: message.into(), data: None, raw: None, http: 200 }
    }
    pub fn http(mut self, status: u16) -> Self {
        self.http = status;
        self
    }
    pub fn data(mut self, data: String) -> Self {
        self.data = Some(data);
        self
    }
    pub fn raw(raw: &str) -> Self {
        #[derive(Deserialize)]
        struct C {
            #[serde(default)]
            code: i64,
        }
        let code = serde_json::from_str::<C>(raw).map(|c| c.code).unwrap_or(-32603);
        RpcErr { code, message: String::new(), data: None, raw: Some(raw.to_string()), http: 200 }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(-32603, message)
    }
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }
    /// The error object as JSON.
    pub fn object(&self) -> String {
        if let Some(r) = &self.raw {
            return r.clone();
        }
        let mut s = format!("{{\"code\":{},\"message\":{}", self.code, json_str(&self.message));
        if let Some(d) = &self.data {
            s.push_str(",\"data\":");
            s.push_str(d);
        }
        s.push('}');
        s
    }
}

impl fmt::Display for RpcErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.raw {
            Some(r) => write!(f, "{r}"),
            None => write!(f, "{} ({})", self.message, self.code),
        }
    }
}

pub type Rpc<T> = Result<T, RpcErr>;

pub fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// The top-level fields of a JSON object, in order, each value kept as raw text.
pub struct Fields<'a>(pub Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Fields<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for V<'a> {
            type Value = Fields<'a>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Fields<'a>, A::Error> {
                let mut v = Vec::with_capacity(m.size_hint().unwrap_or(4));
                while let Some(k) = m.next_key::<String>()? {
                    let val: &'a RawValue = m.next_value()?;
                    v.push((k, val));
                }
                Ok(Fields(v))
            }
        }
        d.deserialize_map(V(std::marker::PhantomData))
    }
}

pub fn fields(raw: &str) -> Option<Fields<'_>> {
    serde_json::from_str(raw).ok()
}

impl<'a> Fields<'a> {
    /// True when a key is there two times. Two JSON readers can then see two different
    /// values, so the gateway refuses such an object where it decides a route.
    pub fn has_duplicates(&self) -> bool {
        self.0.iter().enumerate().any(|(i, (k, _))| self.0[..i].iter().any(|(p, _)| p == k))
    }
    pub fn get(&self, key: &str) -> Option<&'a str> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.get())
    }
    /// The value of a field that holds a JSON string.
    pub fn get_str(&self, key: &str) -> Option<String> {
        serde_json::from_str::<String>(self.get(key)?).ok()
    }
    /// Write the object again. `over` replaces values (or adds them at the end);
    /// a replacement of `None` removes the field.
    pub fn write(&self, over: &[(&str, Option<&str>)]) -> String {
        let mut s = String::with_capacity(self.0.iter().map(|(k, v)| k.len() + v.get().len() + 4).sum::<usize>() + 64);
        s.push('{');
        let mut first = true;
        let mut put = |s: &mut String, k: &str, v: &str| {
            if !first {
                s.push(',');
            }
            first = false;
            s.push_str(&json_str(k));
            s.push(':');
            s.push_str(v);
        };
        for (k, v) in &self.0 {
            match over.iter().find(|(ok, _)| ok == k) {
                Some((_, Some(nv))) => put(&mut s, k, nv),
                Some((_, None)) => {}
                None => put(&mut s, k, v.get()),
            }
        }
        for (k, nv) in over {
            if let Some(nv) = nv
                && !self.0.iter().any(|(fk, _)| fk == k)
            {
                put(&mut s, k, nv);
            }
        }
        s.push('}');
        s
    }
}

/// `*` matches any run of characters. Nothing else is special.
pub fn glob(pat: &str, s: &str) -> bool {
    let (p, s) = (pat.as_bytes(), s.as_bytes());
    let (mut pi, mut si, mut star, mut mark) = (0, 0, usize::MAX, 0);
    while si < s.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = pi;
            mark = si;
            pi += 1;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, data);
    let mut o = [0u8; 32];
    o.copy_from_slice(d.as_ref());
    o
}

pub fn hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(H[(x >> 4) as usize] as char);
        s.push(H[(x & 15) as usize] as char);
    }
    s
}

pub fn unhex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let n = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut o = [0u8; 32];
    for i in 0..32 {
        o[i] = n(b[2 * i])? << 4 | n(b[2 * i + 1])?;
    }
    Some(o)
}

/// Compare two digests in constant time.
pub fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    d == 0
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64(data: &[u8], url: bool) -> String {
    let mut s = String::with_capacity(data.len() * 4 / 3 + 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                let mut ch = B64[(n >> (18 - 6 * i) & 63) as usize] as char;
                if url {
                    ch = match ch {
                        '+' => '-',
                        '/' => '_',
                        c => c,
                    };
                }
                s.push(ch);
            } else if !url {
                s.push('=');
            }
        }
    }
    s
}

pub fn unbase64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The value of an `Mcp-Name` or `Mcp-Param-*` header for `v` (2026-07-28 value encoding).
pub fn header_value(v: &str) -> String {
    let plain = v.bytes().all(|b| (0x20..=0x7e).contains(&b)) && v.trim() == v && !(v.starts_with("=?base64?") && v.ends_with("?="));
    if plain { v.to_string() } else { format!("=?base64?{}?=", base64(v.as_bytes(), false)) }
}

pub fn header_decode(v: &str) -> Option<String> {
    match v.strip_prefix("=?base64?").and_then(|r| r.strip_suffix("?=")) {
        Some(b) => String::from_utf8(unbase64(b)?).ok(),
        None => Some(v.to_string()),
    }
}

/// A new random bearer token: 32 random bytes.
pub fn new_token() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut b).expect("the system random source failed");
    format!("pc_{}", base64(&b, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_works() {
        assert!(glob("*", "a__b"));
        assert!(glob("fs__*", "fs__read"));
        assert!(!glob("fs__*", "git__read"));
        assert!(glob("*__read_*", "fs__read_file"));
        assert!(glob("a*b*c", "aXbYc"));
        assert!(!glob("a*b*c", "aXbY"));
        assert!(glob("exact", "exact"));
        assert!(!glob("exact", "exact1"));
        assert!(!glob("", "x"));
    }

    #[test]
    fn base64_round_trip() {
        for s in ["", "a", "ab", "abc", "Hello, 世界", " padded "] {
            assert_eq!(unbase64(&base64(s.as_bytes(), false)).unwrap(), s.as_bytes());
            assert_eq!(unbase64(&base64(s.as_bytes(), true)).unwrap(), s.as_bytes());
        }
        assert_eq!(header_value("Hello, 世界"), "=?base64?SGVsbG8sIOS4lueVjA==?=");
        assert_eq!(header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(header_value("us-west1"), "us-west1");
        assert_eq!(header_value("=?base64?literal?="), "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?=");
        assert_eq!(header_decode("=?base64?SGVsbG8sIOS4lueVjA==?=").unwrap(), "Hello, 世界");
    }

    #[test]
    fn fields_rewrite_keeps_other_values() {
        let raw = r#"{"name":"a__b","arguments":{"x": [1, 2 ]},"_meta":{"k":1}}"#;
        let f = fields(raw).unwrap();
        assert_eq!(f.get_str("name").unwrap(), "a__b");
        assert_eq!(f.write(&[("name", Some("\"b\""))]), r#"{"name":"b","arguments":{"x": [1, 2 ]},"_meta":{"k":1}}"#);
        assert_eq!(f.write(&[("_meta", None), ("z", Some("1"))]), r#"{"name":"a__b","arguments":{"x": [1, 2 ]},"z":1}"#);
    }

    #[test]
    fn duplicate_keys_and_arrays_are_seen() {
        assert!(fields(r#"{"name":"a","name":"b"}"#).unwrap().has_duplicates());
        assert!(fields(r#"{"name":"a","\u006eame":"b"}"#).unwrap().has_duplicates());
        assert!(!fields(r#"{"name":"a","arguments":{"name":"b"}}"#).unwrap().has_duplicates());
        assert!(parse_msg(r#"[1,"tools/call",{}]"#).is_none());
        assert!(parse_msg(r#"{"id":1,"method":"m","method":"n"}"#).is_none());
        assert_eq!(parse_msg(r#" {"id":1,"method":"m"}"#).unwrap().method.unwrap(), "m");
    }

    #[test]
    fn one_line_removes_raw_line_breaks_only() {
        let body = "{\"a\":\n{\"b\":\"x\\ny é\"}\r\n}".to_string();
        let out = one_line(body);
        assert_eq!(out, "{\"a\": {\"b\":\"x\\ny é\"}  }");
        assert!(serde_json::from_str::<serde_json::Value>(&out).is_ok());
    }

    #[test]
    fn hex_round_trip() {
        let d = sha256(b"abc");
        assert_eq!(hex(&d), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(unhex32(&hex(&d)).unwrap(), d);
        assert!(ct_eq(&d, &d));
    }
}
