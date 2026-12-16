//! Endpoints: each one is a named view of some origin servers, with its own token.
//!
//! An endpoint sees only the servers in its `servers` list, and only the tools that
//! its `tools` and `deny` patterns permit. Everything else does not exist for it.

use crate::config::{Config, EndpointCfg};
use crate::log;
use crate::upstream::{Lists, Server, Sink, add_result_type, param_headers};
use crate::util::*;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// The separator between the server name and the tool name.
pub const SEP: &str = "__";

pub struct State {
    pub cfg: Config,
    pub servers: HashMap<String, Arc<Server>>,
    pub endpoints: HashMap<String, Arc<Endpoint>>,
}

pub struct App {
    pub cfg_path: std::path::PathBuf,
    pub state: RwLock<Arc<State>>,
    /// The name of a server whose lists or definition changed, "@name" for an endpoint with
    /// a new definition, or "*" when the receiver missed events.
    pub changes: tokio::sync::broadcast::Sender<Arc<str>>,
}

pub struct Endpoint {
    pub name: String,
    pub cfg: EndpointCfg,
    pub servers: Vec<Arc<Server>>,
    view: RwLock<Option<Arc<View>>>,
    building: Arc<tokio::sync::Mutex<()>>,
}

/// The state of the stored view of an endpoint.
enum Stored {
    Fresh(Arc<View>),
    /// Correct, but it is time to ask the servers again. It can be used during that.
    Old(Arc<View>),
    /// A list changed, or there is no view: build one before the answer.
    No,
}

/// What an endpoint shows, ready to send. It is built once and used until a list changes.
pub struct View {
    gens: Vec<u64>,
    expires: Option<Instant>,
    lists: Vec<Option<Arc<Lists>>>,
    /// exposed tool name → (server index, tool index)
    tool_route: HashMap<String, (usize, usize)>,
    /// exposed prompt name → (server index, name at the origin)
    prompt_route: HashMap<String, (usize, String)>,
    resource_route: HashMap<String, usize>,
    /// (the text of a URI template before its first variable, server index)
    template_route: Vec<(String, usize)>,
    /// The servers that have resources and that the endpoint shows resources of.
    resource_servers: Vec<usize>,
    tools: String,
    prompts: String,
    resources: String,
    templates: String,
    caps: String,
    instructions: Option<String>,
}

impl App {
    pub fn new(cfg_path: std::path::PathBuf, cfg: Config) -> Arc<App> {
        let (changes, _) = tokio::sync::broadcast::channel(64);
        let state = build_state(cfg, None, &changes);
        Arc::new(App { cfg_path, state: RwLock::new(Arc::new(state)), changes })
    }

    pub fn state(&self) -> Arc<State> {
        self.state.read().unwrap().clone()
    }

    /// Read the configuration file again. A file with an error changes nothing.
    pub fn reload(&self) -> Result<(), String> {
        let cfg = Config::load(&self.cfg_path)?;
        let old = self.state();
        // An editor can make the file empty for a moment before it writes the new text.
        if cfg.endpoints.is_empty() && cfg.servers.is_empty() && !old.endpoints.is_empty() {
            return Err("the file has no servers and no endpoints".into());
        }
        if cfg.listen != old.cfg.listen || cfg.workers != old.cfg.workers {
            log!("listen and workers change only after a restart");
        }
        let new = build_state(cfg, Some(&old), &self.changes);
        for (name, s) in &old.servers {
            if !new.servers.get(name).is_some_and(|n| Arc::ptr_eq(n, s)) {
                s.shutdown();
            }
        }
        log!("configuration loaded: {} servers, {} endpoints", new.servers.len(), new.endpoints.len());
        // Tell the open streams only about what changed: "@name" is an endpoint with a new
        // definition, a plain name is a server with a new definition.
        let mut events: Vec<Arc<str>> = Vec::new();
        for (name, e) in &new.endpoints {
            if old.endpoints.get(name).is_some_and(|o| o.cfg != e.cfg) {
                events.push(format!("@{name}").into());
            }
        }
        for name in old.endpoints.keys().filter(|n| !new.endpoints.contains_key(*n)) {
            events.push(format!("@{name}").into());
        }
        for (name, s) in &new.servers {
            if old.servers.get(name).is_some_and(|o| !Arc::ptr_eq(o, s)) {
                events.push(name.as_str().into());
            }
        }
        *self.state.write().unwrap() = Arc::new(new);
        for e in events {
            let _ = self.changes.send(e);
        }
        Ok(())
    }
}

fn build_state(cfg: Config, old: Option<&State>, changes: &tokio::sync::broadcast::Sender<Arc<str>>) -> State {
    let mut servers = HashMap::new();
    for (name, sc) in &cfg.servers {
        // A server with the same definition keeps its connection.
        let kept = old.filter(|o| o.cfg.cache_dir == cfg.cache_dir).and_then(|o| o.servers.get(name)).filter(|s| s.cfg == *sc).cloned();
        servers.insert(name.clone(), kept.unwrap_or_else(|| Server::new(name, sc.clone(), cfg.cache_dir.as_deref(), changes.clone())));
    }
    let mut endpoints = HashMap::new();
    for (name, ec) in &cfg.endpoints {
        let list = ec.servers.iter().map(|s| servers[s].clone()).collect();
        endpoints.insert(name.clone(), Arc::new(Endpoint { name: name.clone(), cfg: ec.clone(), servers: list, view: RwLock::new(None), building: Arc::new(tokio::sync::Mutex::new(())) }));
    }
    State { cfg, servers, endpoints }
}

impl Endpoint {
    fn permits(&self, canonical: &str) -> bool {
        self.cfg.tools.as_ref().is_none_or(|a| a.iter().any(|p| glob(p, canonical))) && !self.cfg.deny.iter().any(|p| glob(p, canonical))
    }

    fn stored(&self) -> Stored {
        let g = self.view.read().unwrap();
        let Some(v) = g.as_ref() else { return Stored::No };
        if !self.servers.iter().zip(&v.gens).all(|(s, g)| s.generation.load(Ordering::Relaxed) == *g) {
            return Stored::No;
        }
        if v.expires.is_none_or(|e| Instant::now() < e) { Stored::Fresh(v.clone()) } else { Stored::Old(v.clone()) }
    }

    pub async fn view(self: &Arc<Self>) -> Arc<View> {
        match self.stored() {
            Stored::Fresh(v) => return v,
            Stored::Old(v) => {
                // Answer now with the view that we have, and ask the servers again in the
                // background. A server that is slow or down does not delay the clients.
                if let Ok(guard) = self.building.clone().try_lock_owned() {
                    let me = self.clone();
                    tokio::spawn(async move {
                        let v = Arc::new(me.build().await);
                        *me.view.write().unwrap() = Some(v);
                        drop(guard);
                    });
                }
                return v;
            }
            Stored::No => {}
        }
        let _g = self.building.lock().await;
        if let Stored::Fresh(v) | Stored::Old(v) = self.stored() {
            return v;
        }
        let v = Arc::new(self.build().await);
        *self.view.write().unwrap() = Some(v.clone());
        v
    }

    /// Get the lists of all the servers, at the same time. A server that does not answer
    /// in 20 s counts as not available.
    async fn gather(&self) -> Vec<Option<Arc<Lists>>> {
        let tasks: Vec<_> = self.servers.iter().map(|s| tokio::spawn({
            let s = s.clone();
            async move { tokio::time::timeout(Duration::from_secs(20), s.lists()).await.unwrap_or_else(|_| Err(RpcErr::internal("no answer in 20 s"))) }
        })).collect();
        let mut lists = Vec::with_capacity(tasks.len());
        for (s, t) in self.servers.iter().zip(tasks) {
            match t.await {
                Ok(Ok(l)) => lists.push(Some(l)),
                Ok(Err(e)) => {
                    // One server that is down does not take the endpoint down.
                    log!("{}: not available for endpoint {}: {e}", s.name, self.name);
                    lists.push(None);
                }
                Err(_) => lists.push(None),
            }
        }
        lists
    }

    async fn build(&self) -> View {
        // Reading the lists can show that they changed, and that moves the generation of
        // a server. Read again until the generations are the same before and after.
        let read = || self.servers.iter().map(|s| s.generation.load(Ordering::Relaxed)).collect::<Vec<u64>>();
        let (mut gens, mut lists) = (read(), self.gather().await);
        for _ in 0..3 {
            if read() == gens {
                break;
            }
            (gens, lists) = (read(), self.gather().await);
        }
        let mut expires: Option<Instant> = None;
        for l in &lists {
            // Try a server that is down again after 15 s.
            let t = match l {
                Some(l) => l.expires,
                None => Some(Instant::now() + Duration::from_secs(15)),
            };
            if let Some(t) = t {
                expires = Some(expires.map_or(t, |e| e.min(t)));
            }
        }
        let mut v = View { gens, expires, lists: Vec::new(), tool_route: HashMap::new(), prompt_route: HashMap::new(), resource_route: HashMap::new(), template_route: Vec::new(), resource_servers: Vec::new(), tools: String::from("["), prompts: String::from("["), resources: String::from("["), templates: String::from("["), caps: String::new(), instructions: None };
        let push = |list: &mut String, item: &str| {
            if list.len() > 1 {
                list.push(',');
            }
            list.push_str(item);
        };
        let (mut has_prompts, mut has_resources, mut has_completions) = (false, false, false);
        let mut instructions = Vec::new();
        let mut templates_seen = std::collections::HashSet::new();
        let mut down = Vec::new();
        for (si, l) in lists.iter().enumerate() {
            let server = &self.servers[si].name;
            let Some(l) = l else {
                down.push(server.as_str());
                continue;
            };
            for (ti, t) in l.tools.iter().enumerate() {
                let canonical = format!("{server}{SEP}{}", t.name);
                if !self.permits(&canonical) {
                    continue;
                }
                let exposed = if self.cfg.prefix { canonical } else { t.name.clone() };
                if v.tool_route.contains_key(&exposed) {
                    log!("endpoint {}: two servers have a tool named {exposed}; the one of {server} is hidden. Set prefix = true", self.name);
                    continue;
                }
                if self.cfg.prefix {
                    match fields(&t.raw) {
                        Some(f) => push(&mut v.tools, &f.write(&[("name", Some(&json_str(&exposed)))])),
                        None => continue,
                    }
                } else {
                    push(&mut v.tools, &t.raw);
                }
                v.tool_route.insert(exposed, (si, ti));
            }
            if self.cfg.prompts {
                has_prompts |= l.info.has("prompts");
                for (name, raw) in &l.prompts {
                    let exposed = if self.cfg.prefix { format!("{server}{SEP}{name}") } else { name.clone() };
                    if v.prompt_route.contains_key(&exposed) {
                        continue;
                    }
                    match (self.cfg.prefix, fields(raw)) {
                        (true, Some(f)) => push(&mut v.prompts, &f.write(&[("name", Some(&json_str(&exposed)))])),
                        (false, _) => push(&mut v.prompts, raw),
                        _ => continue,
                    }
                    v.prompt_route.insert(exposed, (si, name.clone()));
                }
            }
            if self.cfg.resources {
                has_resources |= l.info.has("resources");
                if l.info.has("resources") {
                    v.resource_servers.push(si);
                }
                for (uri, raw) in &l.resources {
                    if !v.resource_route.contains_key(uri) {
                        push(&mut v.resources, raw);
                        v.resource_route.insert(uri.clone(), si);
                    }
                }
                for (tpl, raw) in &l.templates {
                    if !templates_seen.insert(tpl.clone()) {
                        continue;
                    }
                    push(&mut v.templates, raw);
                    v.template_route.push((tpl.split('{').next().unwrap_or("").to_string(), si));
                }
            }
            has_completions |= l.info.has("completions") && (self.cfg.prompts || self.cfg.resources);
            if let Some(i) = &l.info.instructions
                && !i.trim().is_empty()
            {
                instructions.push(format!("[{server}] {}", i.trim()));
            }
        }
        for l in [&mut v.tools, &mut v.prompts, &mut v.resources, &mut v.templates] {
            l.push(']');
        }
        // The longest template prefix wins.
        v.template_route.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        v.caps = format!(
            "{{\"tools\":{{\"listChanged\":true}}{}{}{}}}",
            if has_prompts { ",\"prompts\":{\"listChanged\":true}" } else { "" },
            if has_resources { ",\"resources\":{\"listChanged\":true}" } else { "" },
            if has_completions { ",\"completions\":{}" } else { "" }
        );
        // Tell the client which servers are missing, so that it does not look for their tools.
        if !down.is_empty() {
            instructions.push(format!("Not available now: {}. Their tools are not in this list.", down.join(", ")));
        }
        v.instructions = (!instructions.is_empty()).then(|| instructions.join("\n"));
        v.lists = lists;
        v
    }
}

impl View {
    pub fn tool_count(&self) -> usize {
        self.tool_route.len()
    }
    pub fn tool_names(&self) -> Vec<&str> {
        let mut n: Vec<&str> = self.tool_route.keys().map(String::as_str).collect();
        n.sort();
        n
    }
    pub fn missing(&self) -> usize {
        self.lists.iter().filter(|l| l.is_none()).count()
    }
}

/// The lists of an endpoint depend on its token, so a shared cache must not keep them.
const CACHE_HINT: &str = "\"ttlMs\":60000,\"cacheScope\":\"private\"";

fn server_info(ep: &Endpoint) -> String {
    format!("{{\"name\":{},\"title\":{},\"version\":\"{VERSION}\"}}", json_str(&format!("plugcode-{}", ep.name)), json_str(&format!("plugcode: {}", ep.name)))
}

fn list_result(key: &str, items: &str, modern: bool) -> String {
    if modern { format!("{{\"resultType\":\"complete\",\"{key}\":{items},{CACHE_HINT}}}") } else { format!("{{\"{key}\":{items}}}") }
}

fn unknown_method(method: &str, modern: bool) -> RpcErr {
    RpcErr::new(-32601, format!("Method not found: {method}")).http(if modern { 404 } else { 200 })
}

/// The top-level fields of `params`. An object with the same key two times is refused:
/// the gateway would route on one value and the origin could read the other.
fn params_of<'a>(params: Option<&'a str>, method: &str) -> Rpc<Fields<'a>> {
    let f = params.and_then(fields).ok_or_else(|| RpcErr::invalid_params(format!("{method} needs params")))?;
    if f.has_duplicates() {
        return Err(RpcErr::invalid_params("params has the same key two times"));
    }
    Ok(f)
}

/// Answer one request for an endpoint. The result is JSON text.
pub async fn handle(ep: &Arc<Endpoint>, modern: bool, method: &str, params: Option<&str>, sink: Option<&Sink>) -> Rpc<String> {
    match method {
        "tools/call" => {
            let f = params_of(params, "tools/call")?;
            let name = f.get_str("name").ok_or_else(|| RpcErr::invalid_params("tools/call needs a tool name"))?;
            let view = ep.view().await;
            // A tool that the endpoint does not permit gets the same answer as a tool
            // that does not exist anywhere.
            let &(si, ti) = view.tool_route.get(&name).ok_or_else(|| RpcErr::invalid_params(format!("Unknown tool: {name}")))?;
            let tool = &view.lists[si].as_ref().expect("routed").tools[ti];
            let rewritten;
            let p = if tool.name == name {
                params.unwrap()
            } else {
                rewritten = f.write(&[("name", Some(&json_str(&tool.name)))]);
                &rewritten
            };
            let extra = param_headers(tool, p);
            ep.servers[si].call("tools/call", Some(p), Some(&tool.name), &extra, modern, sink).await
        }
        "tools/list" => Ok(list_result("tools", &ep.view().await.tools, modern)),
        "ping" if !modern => Ok("{}".into()),
        "initialize" => {
            #[derive(serde::Deserialize)]
            struct P {
                #[serde(default, rename = "protocolVersion")]
                v: String,
            }
            let want = params.and_then(|p| serde_json::from_str::<P>(p).ok()).map(|p| p.v).unwrap_or_default();
            // A client of the modern era does not send `initialize`.
            let version = if LEGACY.contains(&want.as_str()) { want.as_str() } else { LEGACY[0] };
            let view = ep.view().await;
            let instr = view.instructions.as_deref().map(|i| format!(",\"instructions\":{}", json_str(i))).unwrap_or_default();
            Ok(format!("{{\"protocolVersion\":\"{version}\",\"capabilities\":{},\"serverInfo\":{}{instr}}}", view.caps, server_info(ep)))
        }
        "server/discover" => {
            let view = ep.view().await;
            let instr = view.instructions.as_deref().map(|i| format!(",\"instructions\":{}", json_str(i))).unwrap_or_default();
            let versions = std::iter::once(MODERN).chain(LEGACY.iter().copied()).map(|v| format!("\"{v}\"")).collect::<Vec<_>>().join(",");
            Ok(format!("{{\"resultType\":\"complete\",\"supportedVersions\":[{versions}],\"capabilities\":{}{instr},\"_meta\":{{\"io.modelcontextprotocol/serverInfo\":{}}},{CACHE_HINT}}}", view.caps, server_info(ep)))
        }
        "prompts/list" => Ok(list_result("prompts", &ep.view().await.prompts, modern)),
        "resources/list" => Ok(list_result("resources", &ep.view().await.resources, modern)),
        "resources/templates/list" => Ok(list_result("resourceTemplates", &ep.view().await.templates, modern)),
        "prompts/get" => {
            let f = params_of(params, "prompts/get")?;
            let name = f.get_str("name").ok_or_else(|| RpcErr::invalid_params("prompts/get needs a prompt name"))?;
            let view = ep.view().await;
            let (si, origin) = view.prompt_route.get(&name).ok_or_else(|| RpcErr::invalid_params(format!("Unknown prompt: {name}")))?;
            let p = f.write(&[("name", Some(&json_str(origin)))]);
            ep.servers[*si].call("prompts/get", Some(&p), Some(origin), &[], modern, sink).await
        }
        "resources/read" => {
            let f = params_of(params, "resources/read")?;
            let uri = f.get_str("uri").ok_or_else(|| RpcErr::invalid_params("resources/read needs a uri"))?;
            let view = ep.view().await;
            let si = route_resource(&view, &uri).ok_or_else(|| RpcErr::new(if modern { -32602 } else { -32002 }, "Resource not found").data(format!("{{\"uri\":{}}}", json_str(&uri))))?;
            // An error of the server goes to the client as it is, with the code of the server.
            let res = ep.servers[si].call("resources/read", params, Some(&uri), &[], modern, sink).await?;
            Ok(if modern { cacheable(res) } else { res })
        }
        "completion/complete" => {
            params_of(params, "completion/complete")?;
            let mut v: serde_json::Value = params.and_then(|p| serde_json::from_str(p).ok()).ok_or_else(|| RpcErr::invalid_params("completion/complete needs params"))?;
            let view = ep.view().await;
            let si = match v.pointer("/ref/type").and_then(|t| t.as_str()) {
                Some("ref/prompt") => {
                    let name = v.pointer("/ref/name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                    let (si, origin) = view.prompt_route.get(&name).ok_or_else(|| RpcErr::invalid_params(format!("Unknown prompt: {name}")))?;
                    v["ref"]["name"] = origin.clone().into();
                    *si
                }
                Some("ref/resource") => {
                    let uri = v.pointer("/ref/uri").and_then(|n| n.as_str()).unwrap_or("");
                    route_resource(&view, uri).ok_or_else(|| RpcErr::invalid_params("Resource not found"))?
                }
                _ => return Err(RpcErr::invalid_params("completion/complete needs a ref of type ref/prompt or ref/resource")),
            };
            ep.servers[si].call("completion/complete", Some(&v.to_string()), None, &[], modern, sink).await
        }
        // The legacy era lets a client set a log level. The gateway relays no log messages.
        "logging/setLevel" if !modern => Ok("{}".into()),
        _ => Err(unknown_method(method, modern)),
    }
}

fn route_resource(view: &View, uri: &str) -> Option<usize> {
    if let Some(si) = view.resource_route.get(uri) {
        return Some(*si);
    }
    if let Some((_, si)) = view.template_route.iter().find(|(prefix, _)| !prefix.is_empty() && uri.starts_with(prefix.as_str())) {
        return Some(*si);
    }
    // A URI that is in no list. When only one server of the endpoint has resources, it is
    // the only possible owner, and the server decides. With more servers, the owner is
    // not known, and the gateway does not guess.
    match view.resource_servers.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// A `resources/read` result of a legacy origin, for a modern client.
fn cacheable(res: String) -> String {
    let res = add_result_type(res);
    match fields(&res) {
        Some(f) if f.get("ttlMs").is_none() => f.write(&[("ttlMs", Some("0")), ("cacheScope", Some("\"private\""))]),
        _ => res,
    }
}
