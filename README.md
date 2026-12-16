# plugcode

One small binary that merges any MCP servers into as many endpoints as you want.

You have many MCP servers. Each AI client (ChatGPT, Claude, Gemini, Cursor) wants its own
copy of the list. When one server changes, you must change it in each client.

With plugcode, each client has one URL. You change the configuration file one time, and
all clients get the change.

```
ChatGPT ──► /mcp/work ───┐                 ┌──► github (remote)
Claude  ──► /mcp/all  ───┤    plugcode     ├──► files  (local command)
Cursor  ──► /mcp/code ───┘                 └──► notes  (remote)
```

![The plugcode configuration page: servers as rows, endpoints as columns, a checkbox in each cell](docs/images/grid.png)

- **Small.** One static binary of 2.2 MB, with the configuration page in it. About 2 MB of memory when idle. No runtime, no
  database, no Docker.
- **Any mix.** Local servers (stdio) and remote servers (Streamable HTTP, and the old
  HTTP+SSE) together.
- **Many endpoints.** Each endpoint is one URL with its own token and its own set of
  servers and tools.
- **Change one time.** The gateway reads the file again when it changes. Open clients get
  a `list_changed` notification.
- **Closed by default.** Each endpoint needs a token or an OAuth login. The gateway listens on `127.0.0.1`.
  An endpoint sees only what you put in it.
- **Both protocol eras.** It speaks MCP `2026-07-28` (stateless) and the older revisions
  (`2025-11-25` to `2024-11-05`) to clients and to servers, and it translates between them.

The numbers and how to get them again: [bench/RESULTS.md](bench/RESULTS.md).

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/marciob/plugcode/main/install.sh | sh
```

The script gets the release binary for your system (macOS or Linux, ARM or x86-64), checks
its SHA-256 and puts it in `~/.local/bin`. It does not use `sudo`.

From the source: `cargo install --git https://github.com/marciob/plugcode plugcode`.

## Start

1. Make a configuration file with a new token:

   ```sh
   plugcode init
   ```

   The command prints the token one time. Keep it.

2. Open the file (`~/.config/plugcode/plugcode.toml`) and add your servers:

   ```toml
   listen = "127.0.0.1:8808"

   [servers.files]
   command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "/Users/me/docs"]

   [servers.notes]
   url = "https://notes.example.com/mcp"
   headers = { Authorization = "Bearer ${NOTES_TOKEN}" }

   [endpoints.all]
   servers = ["files", "notes"]
   token_sha256 = "…"          # written by `plugcode init`
   ```

3. Start the gateway:

   ```sh
   plugcode
   ```

4. Give the client the URL `http://127.0.0.1:8808/mcp/all` and the header
   `Authorization: Bearer <token>`.

To see what each endpoint shows, run `plugcode check`.

## Configure in the browser

```sh
plugcode ui
```

The command opens a page with one grid: the servers are the rows, the endpoints are the
columns. Check a cell to give an endpoint a server, or open a server to choose its tools
one by one. The page also adds servers (with a connection test), makes endpoints and
tokens, and shows the lines to paste in Claude Code, Cursor and other clients.

| Add a server and test the connection | Connect a client to an endpoint |
|---|---|
| ![The sheet to add a server, after a connection test that found 5 tools](docs/images/add-server.png) | ![The sheet that shows the address, the token and the command for Claude Code](docs/images/connect.png) |

- Nothing is written until you click **Save**. Then the gateway reads the file again.
- `plugcode ui` also starts the gateway when it does not run yet.
- The page listens only on `127.0.0.1`, and only the address that the command prints opens
  it: that address holds a key that is new for each run.
- The page writes the file again from its own data. Comments in the file are not kept;
  the old file is kept as `plugcode.toml.bak`.

## Endpoints

An endpoint is a named view. Make as many as you want from the same servers.

```toml
[endpoints.readonly]
servers = ["files"]
tools = ["files__read_*", "files__list_*"]   # only these tools
deny = ["files__read_secret"]                # never these
token_sha256 = "…"                           # run: plugcode token
```

| Key | Meaning | Default |
|---|---|---|
| `servers` | The servers that the endpoint can see. | necessary |
| `token_sha256` | SHA-256 of the token. Make both with `plugcode token`. | necessary |
| `token` | The token as text. `"${NAME}"` reads an environment variable. | |
| `tools` | Patterns for permitted tools. `*` matches any text. | all tools |
| `deny` | Patterns for tools that are never shown. | none |
| `prefix` | `true`: tool names are `server__tool`. `false`: the names of the origin. | `true` |
| `resources`, `prompts` | Show resources and prompts of the servers. | `true`; `false` when `tools` or `deny` is set |
| `url_token` | Accept the token in the URL: `/mcp/<name>/<token>`. | `false` |
| `auth = "none"` | No token. Permitted only when `listen` is a loopback address. | |
| `auth = "jwt"` | Clients log in with OAuth at your authorization server. See [OAuth](#oauth). | |
| `auth = "login"` | Clients log in with OAuth at the gateway, with your password. See [Login at the gateway](#login-at-the-gateway). | |

A tool that an endpoint does not permit gives the same answer as a tool that does not
exist.

## Servers

| Key | Meaning | Default |
|---|---|---|
| `command` | A local server: the program and its arguments. | |
| `env` | Environment variables for a local server. | none |
| `cwd` | The directory where a local server starts. | |
| `inherit_env` | `true`: give the local server all variables of the gateway. | `false` |
| `url` | A remote server (Streamable HTTP, or the old HTTP+SSE). | |
| `headers` | HTTP headers for a remote server. | none |
| `timeout` | Seconds to wait for one answer. | `300` |
| `idle_stop` | Stop a local server after this many seconds without a call. `0` = never. | `0` |
| `refresh` | Seconds before the gateway reads the lists of a server again. | `300` remote, `0` local |
| `protocol` | `auto`, `legacy` or `modern`. | `auto` |

Top-level keys: `listen` (`127.0.0.1:8808`), `workers` (`1`; `0` = one per CPU core),
`max_body` (4 MiB), `allowed_origins` (none), `cache_dir` (`~/.cache/plugcode`, `"off"`
to disable), `public_url` (none; necessary for `auth = "jwt"` and `auth = "login"`), `[login]` (none).

## OAuth

Cloud clients such as claude.ai and ChatGPT connect to a remote MCP server with OAuth. With
`auth = "jwt"`, the client logs in at your authorization server (for example Auth0,
Keycloak, Ory or your own), and the gateway checks the access token (a JWT) of each request.
The gateway does not issue tokens.

```toml
public_url = "https://mcp.example.com"     # the address of your HTTPS tunnel or proxy

[endpoints.all]
servers = ["files", "notes"]
auth = "jwt"
issuer = "https://login.example.com"
scopes = ["mcp"]
```

The client gets the URL `https://mcp.example.com/mcp/all`. It finds the rest by itself.

| Key | Meaning | Default |
|---|---|---|
| `issuer` | The URL of the authorization server, exactly as in the `iss` of its tokens. | necessary |
| `audience` | The `aud` that a token must have. | the endpoint URL |
| `scopes` | The scopes that a token must have, all of them. | none |
| `jwks_url` | The address of the public keys. | from the metadata of `issuer` |
| `require_at_jwt` | Accept only tokens with `typ` = `at+jwt` (RFC 9068). Set `false` if your server writes `JWT`. | `true` |

What the gateway does:

- It serves the Protected Resource Metadata of the endpoint (RFC 9728) at
  `/.well-known/oauth-protected-resource/mcp/<name>`. A request with no valid token gets
  `401` with a `WWW-Authenticate` header that names this address.
- It gets the keys from the metadata of the issuer (RFC 8414, then OpenID Connect), or from
  `jwks_url`. It keeps them for one hour. A token with a new key id makes it get the keys
  again, at most once in 30 s.
- It accepts ES256, RS256 and EdDSA. It checks the signature, `typ`, `iss`, `aud`, `exp`,
  `nbf` and the scopes (`scope`, or `scp`). It accepts 60 s of clock difference.
- A token without the scopes gets `403 insufficient_scope`. Other bad tokens get
  `401 invalid_token`.
- A stream (GET, or a subscription) ends when the token of its request expires.
- An endpoint with a static token shows no metadata. A wrong name and a wrong token still
  get the same answer.

Set `audience` to the endpoint URL in your authorization server, or set `audience` here to
what your server writes in `aud`. A token for one endpoint must not open another endpoint:
give each endpoint its own audience.

### Login at the gateway

With no authorization server, the gateway can be one. You log in with a password when a
client connects.

1. Make the password line:

   ```sh
   plugcode passwd
   ```

2. Put it in the file, and set `auth = "login"` on the endpoints:

   ```toml
   public_url = "https://mcp.example.com"

   [login]
   password = "pbkdf2-sha256$600000$…"     # written by `plugcode passwd`

   [endpoints.all]
   servers = ["files", "notes"]
   auth = "login"
   ```

3. Give the client the URL `https://mcp.example.com/mcp/all`. The client opens a login page
   in your browser. Type the password and click **Allow**.

What the gateway does:

- It serves the metadata of an authorization server (RFC 8414) at
  `/.well-known/oauth-authorization-server`, and `/oauth/register`, `/oauth/authorize` and
  `/oauth/token`.
- A client registers itself (RFC 7591), or gives an HTTPS `client_id` with a Client ID
  Metadata Document. The login page shows the name of the client, says when the gateway
  did not check that name, and shows where the browser goes after the login.
- PKCE (S256) and the `resource` parameter (RFC 8707) are necessary. A code works one time,
  for 60 s. An access token is for one endpoint and works for one hour. A refresh token
  works one time and for 30 days; a refresh token that a wrong client shows is revoked.
- After 5 wrong passwords in one minute, the login waits for the rest of that minute.
- The password is kept as a PBKDF2-SHA256 hash (600,000 iterations).
- Two files, mode 600, next to the configuration file: `plugcode-oauth.key` (the signing
  key) and `plugcode-oauth.json` (clients, and the SHA-256 of the refresh tokens). Delete
  the key to make all tokens invalid at once.

## How it stays small

- All clients share one connection to each origin server. Ten clients do not start ten
  copies of a local server.
- A local server starts on its first call. The gateway keeps the tool list of the last run
  on disk, so `tools/list` does not start a process.
- An endpoint view (the merged tool list and the routes) is built one time and sent as
  ready bytes until a list changes.
- The gateway does not parse the arguments and results of a call. It reads the envelope
  and copies the remainder.
- One thread by default. Each extra worker is one thread with its own event loop, and a
  call never moves between threads.

## Security

- Each endpoint needs a token or `auth = "jwt"`. A configuration without one does not load.
- The gateway compares the SHA-256 of tokens in constant time. A wrong token and a wrong
  endpoint name get the same answer.
- The default address is `127.0.0.1`. `auth = "none"` is refused on other addresses.
- A request with an `Origin` header that is not permitted gets `403` (DNS rebinding).
- A local server gets a clean environment: `PATH`, `HOME`, a few locale variables, and
  what you write in `env`. It does not get the secrets of the gateway or of other servers.
- The gateway makes no outgoing connection apart from the servers in the file and, with
  `auth = "jwt"`, the authorization server. It has no telemetry and no update check.
- The token is not in the configuration file when you use `token_sha256`.

To use an endpoint from a cloud client (ChatGPT, Gemini), put an HTTPS tunnel or a reverse
proxy in front of the gateway. The gateway does not do TLS for clients.

## Clients that can only start a process

```json
{ "command": "plugcode", "args": ["stdio", "all", "-c", "/path/plugcode.toml"] }
```

## Status

Version 0.2. These parts are not done:

- **More login methods.** `auth = "login"` has only a password. A passkey and a login with
  Google (OpenID Connect) are planned.
- **OAuth to origin servers.** The gateway does not log in to a remote server with OAuth.
  Use static headers.
- **The old HTTP+SSE transport for clients.** A remote server can use it; the gateway finds
  that out automatically. A client must use Streamable HTTP or stdio.
- **Sampling, elicitation and roots** for legacy servers. A client and a server that both
  speak `2026-07-28` can use them, because that revision carries them inside results.
- **Resource subscriptions.**
- **Windows.**

## Develop

```sh
cargo build --release
cargo test --release            # unit tests
python3 tests/e2e.py            # end-to-end: equivalence, isolation, reload, lifecycle
python3 bench/run.py            # the benchmark (see bench/README.md)
```

MIT licence.
