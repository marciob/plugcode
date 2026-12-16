//! plugcode: one small binary that merges any MCP servers into as many endpoints as you want.

mod authz;
mod config;
mod gateway;
mod jwt;
mod server;
mod ui;
mod upstream;
mod util;

use config::Config;
use gateway::App;
use std::path::PathBuf;
use std::time::Duration;

const HELP: &str = "plugcode - merge MCP servers into endpoints

USAGE
  plugcode [serve] [-c FILE]     Start the gateway.
  plugcode ui [-c FILE]          Start the gateway and open the configuration page in the browser.
  plugcode init [-c FILE]        Write a first configuration file with a new token.
  plugcode token                 Make a new token for an endpoint.
  plugcode passwd [--stdin]      Make the password line for [login] (OAuth login at the gateway).
  plugcode check [-c FILE]       Connect to each server and show what each endpoint sees.
  plugcode stdio NAME [-c FILE]  Serve the endpoint NAME on stdin and stdout.
  plugcode version

OPTIONS
  -c, --config FILE   The configuration file. Default: ./plugcode.toml, then
                      ~/.config/plugcode/plugcode.toml.
  -v                  Show debug messages and the stderr of local servers.
  -q                  Show errors only.
  --port N            For `ui`: the port of the configuration page. Default: 8809.
  --no-open           For `ui`: do not open the browser.

The gateway reads the configuration file again when the file changes.
Each endpoint is at http://<listen>/mcp/<name> and needs its token:
  Authorization: Bearer <token>
";

const STARTER: &str = r#"# plugcode configuration. The gateway reads this file again when it changes.

listen = "127.0.0.1:8808"

# ── Origin servers ──────────────────────────────────────────────────────────
# A local server (a command) or a remote server (a url). "${NAME}" is replaced
# with the environment variable NAME. A local server gets a clean environment:
# PATH, HOME, a few basic variables (USER, LANG, TMPDIR, SHELL, TZ), and the
# variables that you write in `env`. It does not get the other variables of the gateway.

# [servers.files]
# command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

# [servers.notes]
# url = "https://example.com/mcp"
# headers = { Authorization = "Bearer ${NOTES_TOKEN}" }

# ── Endpoints ───────────────────────────────────────────────────────────────
# Each endpoint is one URL: http://127.0.0.1:8808/mcp/<name>
# An endpoint sees only the servers in `servers`. Tool names are <server>__<tool>.

# [endpoints.all]
# servers = ["files", "notes"]
# token_sha256 = "@HASH@"

# [endpoints.readonly]
# servers = ["files"]
# tools = ["files__read_*", "files__list_*"]   # only these tools
# deny = ["files__read_secret"]                # never these
# token_sha256 = "<run: plugcode token>"
"#;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("plugcode: {msg}");
    std::process::exit(1)
}

fn default_config() -> PathBuf {
    let local = PathBuf::from("plugcode.toml");
    if local.exists() {
        return local;
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/plugcode/plugcode.toml")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(2).build().unwrap_or_else(|e| die(format!("cannot start: {e}")))
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut cfg_path = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-c" | "--config" => {
                if i + 1 >= args.len() {
                    die("-c needs a file name");
                }
                cfg_path = Some(PathBuf::from(args.remove(i + 1)));
                args.remove(i);
            }
            "-v" => {
                util::set_log_level(2);
                args.remove(i);
            }
            "-q" => {
                util::set_log_level(0);
                args.remove(i);
            }
            _ => i += 1,
        }
    }
    let cfg_path = cfg_path.unwrap_or_else(default_config);
    match args.first().map(String::as_str).unwrap_or("serve") {
        "serve" => serve(cfg_path),
        "init" => init(cfg_path),
        "ui" => ui_command(cfg_path, &args[1..]),
        "token" => {
            let t = util::new_token();
            println!("Token (give it to the client; it is not shown again):\n  {t}\n\nLine for the endpoint in the configuration file:\n  token_sha256 = \"{}\"", util::hex(&util::sha256(t.as_bytes())));
        }
        "check" => check(cfg_path),
        "passwd" => passwd(args.iter().any(|a| a == "--stdin")),
        "stdio" => {
            let Some(name) = args.get(1) else { die("stdio needs the name of an endpoint") };
            util::set_log_level(util::LOG_LEVEL.load(std::sync::atomic::Ordering::Relaxed).min(1));
            let cfg = Config::load(&cfg_path).unwrap_or_else(|e| die(e));
            runtime().block_on(async {
                let app = App::new(cfg_path, cfg);
                let Some(ep) = app.state().endpoints.get(name).cloned() else { die(format!("no endpoint named \"{name}\"")) };
                server::stdio(ep).await;
                stop_all(&app).await;
            });
        }
        "version" | "--version" | "-V" => println!("plugcode {}", util::VERSION),
        "help" | "--help" | "-h" => print!("{HELP}"),
        other => die(format!("\"{other}\" is not a command. Run `plugcode help`")),
    }
}

/// Read a password from the terminal with no echo, or one line from stdin.
fn read_password(prompt: &str, stdin: bool) -> String {
    use std::io::{BufRead, Write};
    if stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).unwrap_or_else(|e| die(e));
        return line.trim_end_matches(['\r', '\n']).to_string();
    }
    let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").unwrap_or_else(|_| die("no terminal; use --stdin"));
    let stty = |arg: &str| std::process::Command::new("stty").arg(arg).stdin(tty.try_clone().unwrap()).status();
    let mut out = tty.try_clone().unwrap();
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
    let _ = stty("-echo");
    let mut line = String::new();
    let r = std::io::BufReader::new(tty.try_clone().unwrap()).read_line(&mut line);
    let _ = stty("echo");
    let _ = writeln!(out);
    r.unwrap_or_else(|e| die(e));
    line.trim_end_matches(['\r', '\n']).to_string()
}

/// `plugcode passwd`: make the password line for `[login]`.
fn passwd(stdin: bool) {
    let p = read_password("New password: ", stdin);
    if p.chars().count() < 12 {
        die("the password must have 12 characters or more");
    }
    if !stdin && read_password("Type it again: ", false) != p {
        die("the two passwords are not the same");
    }
    let line = authz::hash_password(&p);
    if stdin {
        println!("{line}");
    } else {
        println!("\nPut these lines in the configuration file:\n\n[login]\npassword = \"{line}\"\n\nThen set auth = \"login\" on an endpoint, and public_url at the top of the file.");
    }
}

fn init(path: PathBuf) {
    if path.exists() {
        die(format!("{} exists already; it is not changed", path.display()));
    }
    let token = util::new_token();
    let text = STARTER.replace("@HASH@", &util::hex(&util::sha256(token.as_bytes())));
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(d).unwrap_or_else(|e| die(format!("cannot make {}: {e}", d.display())));
    }
    std::fs::write(&path, text).unwrap_or_else(|e| die(format!("cannot write {}: {e}", path.display())));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    println!("Wrote {}.\n\nToken for the endpoint \"all\" (it is not shown again):\n  {token}\n\nNext: add your servers to the file, remove the \"#\" from [endpoints.all], then run `plugcode`.", path.display());
}

/// Stop all local servers, and do not return while one of their processes is there:
/// ask (SIGTERM), wait up to 2 s, then end what remains (SIGKILL).
pub(crate) async fn stop_all(app: &App) {
    let state = app.state();
    let groups: Vec<u32> = state.servers.values().filter_map(|s| s.group()).collect();
    for s in state.servers.values() {
        s.shutdown();
    }
    for _ in 0..40 {
        if !groups.iter().any(|g| upstream::group_alive(*g)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for g in groups {
        upstream::group_kill(g);
    }
}

fn check(path: PathBuf) {
    let cfg = Config::load(&path).unwrap_or_else(|e| die(e));
    let failed = runtime().block_on(async {
        let app = App::new(path, cfg);
        let state = app.state();
        let mut failed = 0;
        let mut names: Vec<_> = state.endpoints.keys().cloned().collect();
        names.sort();
        for name in names {
            let ep = &state.endpoints[&name];
            let view = ep.view().await;
            failed += view.missing();
            println!("\nendpoint {name}  (servers: {})  {} tools{}", ep.cfg.servers.join(", "), view.tool_count(), if view.missing() > 0 { format!("  — {} server(s) NOT available", view.missing()) } else { String::new() });
            for t in view.tool_names() {
                println!("  {t}");
            }
        }
        stop_all(&app).await;
        failed
    });
    if failed > 0 {
        std::process::exit(2);
    }
}

fn serve(path: PathBuf) {
    let cfg = Config::load(&path).unwrap_or_else(|e| die(e));
    let listen = cfg.listen;
    let rt = runtime();
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(listen).await.unwrap_or_else(|e| die(format!("cannot listen on {listen}: {e}")));
        gateway(path, cfg, listener).await;
    });
    rt.shutdown_timeout(Duration::from_millis(200));
}

/// Wait for ctrl-c or SIGTERM.
async fn until_stopped() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// `plugcode ui`: the configuration page, and the gateway too when it does not run already.
fn ui_command(path: PathBuf, args: &[String]) {
    let mut port: u16 = 8809;
    let mut open = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                port = args.get(i + 1).and_then(|p| p.parse().ok()).unwrap_or_else(|| die("--port needs a number"));
                i += 1;
            }
            "--no-open" => open = false,
            other => die(format!("ui: \"{other}\" is not an option")),
        }
        i += 1;
    }
    if !path.exists() {
        if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(d).unwrap_or_else(|e| die(format!("cannot make {}: {e}", d.display())));
        }
        std::fs::write(&path, "listen = \"127.0.0.1:8808\"\n").unwrap_or_else(|e| die(format!("cannot write {}: {e}", path.display())));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        log!("made a new configuration file: {}", path.display());
    }
    let rt = runtime();
    rt.block_on(async move {
        let mut bound = None;
        for p in port..port.saturating_add(20) {
            if let Ok(l) = tokio::net::TcpListener::bind(("127.0.0.1", p)).await {
                bound = Some((l, p));
                break;
            }
        }
        let Some((listener, port)) = bound else { die(format!("cannot listen on 127.0.0.1:{port}")) };
        let key = util::new_token();
        let page = ui::Ui { cfg_path: path.clone(), key_hash: util::sha256(key.as_bytes()) };
        tokio::spawn(ui::serve(std::sync::Arc::new(page), listener));
        // The key is after the "#", so the browser does not send it in a request line.
        let url = format!("http://127.0.0.1:{port}/#{key}");
        println!("Configuration page (the key in the address is for this run only):\n  {url}\n\nStop with ctrl-c.");
        if open {
            let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
            let _ = std::process::Command::new(program).arg(&url).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
        }
        // Start the gateway too, when the file is correct and no gateway uses the address.
        match Config::load(&path) {
            Ok(cfg) => match tokio::net::TcpListener::bind(cfg.listen).await {
                Ok(l) => gateway(path, cfg, l).await,
                Err(_) => {
                    log!("{} is in use: a gateway runs already, and it reads the changes of the file", cfg.listen);
                    until_stopped().await;
                }
            },
            Err(e) => {
                log!("the gateway is not started: {e}");
                until_stopped().await;
            }
        }
    });
    rt.shutdown_timeout(Duration::from_millis(200));
}

/// Run the gateway until ctrl-c or SIGTERM.
async fn gateway(path: PathBuf, cfg: Config, listener: tokio::net::TcpListener) {
    let listen = cfg.listen;
    let workers = cfg.workers;
    {
        let app = App::new(path.clone(), cfg);
        {
            let s = app.state();
            log!("plugcode {} on http://{listen} — {} servers, {} endpoints", util::VERSION, s.servers.len(), s.endpoints.len());
            let mut names: Vec<_> = s.endpoints.keys().collect();
            names.sort();
            for n in names {
                log!("  http://{listen}/mcp/{n}  ← {}", s.endpoints[n].cfg.servers.join(", "));
            }
        }
        // Read the configuration again when the file changes, or on SIGHUP.
        let watcher = app.clone();
        tokio::spawn(async move {
            let mtime = |p: &PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            let mut last = mtime(&path);
            let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).expect("signal");
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            let mut sweep = 0u32;
            loop {
                let forced = tokio::select! {
                    _ = tick.tick() => false,
                    _ = hup.recv() => true,
                };
                let mut now = mtime(&path);
                if forced || now != last {
                    // An editor can write the file in two steps. Wait until it is the same
                    // for 300 ms.
                    loop {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        let again = mtime(&path);
                        if again == now {
                            break;
                        }
                        now = again;
                    }
                    last = now;
                    if let Err(e) = watcher.reload() {
                        log!("the new configuration has an error and is ignored: {e}");
                    }
                }
                // Stop local servers that had no call for their `idle_stop` time.
                sweep += 1;
                if sweep % 5 == 0 {
                    for s in watcher.state().servers.values() {
                        s.stop_if_idle();
                    }
                }
            }
        });
        tokio::select! {
            _ = server::serve(app.clone(), listener, workers) => {}
            _ = until_stopped() => {}
        }
        stop_all(&app).await;
    }
}
