#!/usr/bin/env node
// Interoperability test for plugcode: real MCP servers, official client SDKs.
// Usage: node run.mjs [-v]      (see README.md)
import { spawn, execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Client as C1 } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport as Stdio1 } from '@modelcontextprotocol/sdk/client/stdio.js';
import { StreamableHTTPClientTransport as Http1 } from '@modelcontextprotocol/sdk/client/streamableHttp.js';
import { SSEClientTransport as Sse1 } from '@modelcontextprotocol/sdk/client/sse.js';
import { CreateMessageRequestSchema, ElicitRequestSchema, ListRootsRequestSchema, ToolListChangedNotificationSchema } from '@modelcontextprotocol/sdk/types.js';
import { Client as C2, StreamableHTTPClientTransport as Http2 } from '@modelcontextprotocol/client';
import { StdioClientTransport as Stdio2 } from '@modelcontextprotocol/client/stdio';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const VERBOSE = process.argv.includes('-v');
const BIN = path.resolve(HERE, '../../target/release/plugcode');
const RUN = path.join(HERE, '.run');
const NODE = process.execPath;
const MOD = path.join(HERE, 'node_modules/@modelcontextprotocol');
const VENV = path.join(HERE, '.venv/bin');
const VENV_OLD = path.join(HERE, '.venv-old/bin');
const GW_PORT = 19500, EV_PORT = 19510, WEB_PORT = 19511;
const GW = `http://127.0.0.1:${GW_PORT}/mcp`;
const TOKEN = 'interop-token-all-0123456789abcdef', TOKEN_SUB = 'interop-token-sub-0123456789abcdef';
const FS_A = path.join(RUN, 'fsA'), FS_B = path.join(RUN, 'fsB');
const PAGE = `http://127.0.0.1:${WEB_PORT}/page.html`;
const MODERN = '2026-07-28';

// ── results ────────────────────────────────────────────────────────────────
const tally = { PASS: 0, FAIL: 0, SKIP: 0 };
const failures = [];
function check(status, name, note = '') {
  tally[status]++;
  note = String(note).replace(/\s+/g, ' ').trim();
  console.log(`${status} ${name}${note ? '  -- ' + note : ''}`);
  if (status === 'FAIL') failures.push(`${name}  -- ${note}`);
}
const info = (m) => console.log(`INFO ${m}`);
const ok = (cond, name, note = '') => check(cond ? 'PASS' : 'FAIL', name, cond ? '' : note);

// ── processes ──────────────────────────────────────────────────────────────
const procs = [];
function start(cmd, args, opts = {}) {
  const p = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'], ...opts });
  p.log = '';
  p.stdout.on('data', (d) => (p.log += d));
  p.stderr.on('data', (d) => (p.log += d));
  procs.push(p);
  return p;
}
function killAll() {
  for (const p of procs) if (p.exitCode === null && p.signalCode === null) try { p.kill('SIGTERM'); } catch {}
}
process.on('exit', killAll);
for (const s of ['SIGINT', 'SIGTERM']) process.on(s, () => { killAll(); process.exit(130); });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function waitHttp(url, ms = 15000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    try { await fetch(url, { method: 'GET' }); return true; } catch { await sleep(100); }
  }
  return false;
}
function ps(pid) {
  try { return execFileSync('ps', ['-o', 'rss=,command=', '-p', String(pid)]).toString().trim(); } catch { return ''; }
}
const rssKb = (pid) => parseInt(ps(pid)) || 0;
function children(pid) {
  try { return execFileSync('pgrep', ['-P', String(pid)]).toString().trim().split('\n').filter(Boolean).map(Number); } catch { return []; }
}
function tree(pid) { return [pid, ...children(pid).flatMap(tree)]; }

// ── comparison helpers ─────────────────────────────────────────────────────
function canon(v) {
  if (Array.isArray(v)) return v.map(canon);
  if (v && typeof v === 'object') {
    const o = {};
    for (const k of Object.keys(v).sort()) if (v[k] !== undefined) o[k] = canon(v[k]);
    return o;
  }
  return v;
}
const short = (v) => { const s = JSON.stringify(v); return s === undefined ? 'undefined' : s.length > 90 ? s.slice(0, 90) + '…' : s; };
function firstDiff(a, b, p = '$') {
  if (a === b) return null;
  if (a === null || b === null || typeof a !== typeof b || Array.isArray(a) !== Array.isArray(b) || typeof a !== 'object') return `${p}: direct ${short(a)} / gateway ${short(b)}`;
  if (Array.isArray(a)) {
    if (a.length !== b.length) return `${p}: length ${a.length} / ${b.length}`;
    for (let i = 0; i < a.length; i++) { const d = firstDiff(a[i], b[i], `${p}[${i}]`); if (d) return d; }
    return null;
  }
  for (const k of new Set([...Object.keys(a), ...Object.keys(b)])) { const d = firstDiff(a[k], b[k], `${p}.${k}`); if (d) return d; }
  return null;
}
/** Replace every value with its type; a string that holds JSON is opened. */
function shape(v) {
  if (Array.isArray(v)) return v.map(shape);
  if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, shape(x)]));
  if (typeof v === 'string' && /^\s*[[{]/.test(v)) { try { return { json: shape(JSON.parse(v)) }; } catch {} }
  return typeof v;
}
const loose = (v) => (v && v.content ? { isError: !!v.isError, types: v.content.map((c) => c.type) } : shape(v));
const norm = (v) => canon(JSON.parse(JSON.stringify(v ?? null).replaceAll(FS_A, '<ROOT>').replaceAll(FS_B, '<ROOT>')));
// Fields that belong to the protocol era, not to the answer of the origin.
const ERA_KEYS = ['resultType', 'ttlMs', 'cacheScope'];
const noEra = (v) => (v && typeof v === 'object' && !Array.isArray(v) ? Object.fromEntries(Object.entries(v).filter(([k]) => !ERA_KEYS.includes(k))) : v);
/** Compare two outcomes ({ok}|{err}). mode: exact | shape | loose. */
function compare(name, d, g, mode = 'exact') {
  if (d.err || g.err) {
    if (d.err && g.err) {
      if (d.err.code === g.err.code) return check('PASS', name, `both fail with code ${d.err.code}${d.err.message === g.err.message ? '' : ` (message differs: direct "${d.err.message.slice(0, 70)}" / gateway "${g.err.message.slice(0, 70)}")`}`);
      return check('FAIL', name, `error code: direct ${d.err.code} "${d.err.message.slice(0, 80)}" / gateway ${g.err.code} "${g.err.message.slice(0, 80)}"`);
    }
    return check('FAIL', name, d.err ? `direct fails (${d.err.code} ${d.err.message.slice(0, 100)}), gateway answers ${short(g.ok)}` : `direct answers, gateway fails: ${g.err.code} ${g.err.message.slice(0, 160)}`);
  }
  const f = mode === 'shape' ? shape : mode === 'loose' ? loose : (x) => x;
  let a = f(norm(d.ok)), b = f(norm(g.ok));
  let diff = firstDiff(a, b);
  if (!diff) return check('PASS', name, mode === 'exact' ? '' : `${mode} only: the output is not deterministic`);
  const diff2 = firstDiff(noEra(a), noEra(b));
  if (!diff2) return check('PASS', name, `equal apart from era fields (${diff})`);
  check('FAIL', name, diff2);
}

// ── clients ────────────────────────────────────────────────────────────────
const SDK1 = JSON.parse(fs.readFileSync(path.join(MOD, 'sdk/package.json'))).version;
const SDK2 = JSON.parse(fs.readFileSync(path.join(MOD, 'client/package.json'))).version;
const FULL_CAPS = { sampling: {}, elicitation: {}, roots: { listChanged: true } };
const SAMPLE = { role: 'assistant', content: { type: 'text', text: 'sampled by the test client' }, model: 'interop-test', stopReason: 'endTurn' };
const ROOTS = { roots: [{ uri: 'file:///interop-root', name: 'interop' }] };

/** Connect an official SDK client. era: 'legacy' = @modelcontextprotocol/sdk v1; 'modern' | 'auto' = @modelcontextprotocol/client v2. */
async function connect(target, era = 'legacy', { caps = false, timeout = 30000 } = {}) {
  const v1 = era === 'legacy';
  const capabilities = caps ? FULL_CAPS : {};
  const c = v1
    ? new C1({ name: 'interop-ts-v1', version: SDK1 }, { capabilities })
    : new C2({ name: 'interop-ts-v2', version: SDK2 }, { capabilities, versionNegotiation: { mode: era === 'auto' ? 'auto' : { pin: MODERN }, probe: { timeoutMs: 8000 } } });
  const seen = { sampling: 0, elicitation: 0, roots: 0 };
  if (caps) {
    const hs = [
      ['sampling/createMessage', CreateMessageRequestSchema, () => { seen.sampling++; return SAMPLE; }],
      ['elicitation/create', ElicitRequestSchema, () => { seen.elicitation++; return { action: 'decline' }; }],
      ['roots/list', ListRootsRequestSchema, () => { seen.roots++; return ROOTS; }],
    ];
    for (const [m, schema, h] of hs) v1 ? c.setRequestHandler(schema, async () => h()) : c.setRequestHandler(m, async () => h());
  }
  let t;
  if (target.url) {
    const o = { requestInit: { headers: target.token ? { Authorization: `Bearer ${target.token}` } : {} } };
    t = v1 ? new Http1(new URL(target.url), o) : new Http2(new URL(target.url), o);
  } else {
    const o = { command: target.command[0], args: target.command.slice(1), env: { PATH: process.env.PATH, HOME: process.env.HOME, ...(target.env || {}) }, stderr: 'ignore' };
    t = v1 ? new Stdio1(o) : new Stdio2(o);
  }
  c.onerror = () => {};
  await c.connect(t, { timeout: 15000 });
  const opt = (o = {}) => ({ timeout, ...o });
  const wrap = async (f) => { try { return { ok: await f() }; } catch (e) { return { err: { code: e?.code ?? 'none', message: String(e?.message ?? e) } }; } };
  // Read every page of a list.
  const all = async (method, key) => {
    const out = { [key]: [], pages: 0 };
    let cursor;
    do { const r = await c[method](cursor ? { cursor } : undefined, opt()); out[key].push(...r[key]); out.pages++; cursor = r.nextCursor; } while (cursor && out.pages < 100);
    return out;
  };
  return {
    c, era, seen,
    version: () => (v1 ? c.getServerVersion() : c.getServerVersion?.()),
    caps: () => c.getServerCapabilities(),
    protocol: () => (v1 ? c.transport?.protocolVersion ?? c.getNegotiatedProtocolVersion?.() : c.getNegotiatedProtocolVersion()),
    tools: () => wrap(() => all('listTools', 'tools')),
    call: (name, args, o = {}) => wrap(() => (v1 ? c.callTool({ name, arguments: args }, undefined, opt(o)) : c.callTool({ name, arguments: args }, opt(o)))),
    prompts: () => wrap(() => all('listPrompts', 'prompts')),
    prompt: (name, args) => wrap(() => c.getPrompt({ name, arguments: args }, opt())),
    resources: () => wrap(() => all('listResources', 'resources')),
    templates: () => wrap(() => all('listResourceTemplates', 'resourceTemplates')),
    read: (uri) => wrap(() => c.readResource({ uri }, opt())),
    complete: (params) => wrap(() => c.complete(params, opt())),
    ping: () => wrap(() => c.ping(opt())),
    close: async () => { try { await c.close(); } catch {} },
  };
}
const gwTarget = (ep = 'all', token = TOKEN) => ({ url: `${GW}/${ep}`, token });

// ── origin servers ─────────────────────────────────────────────────────────
const ORIGINS = {
  // `protocol` is the setting in the gateway configuration (none = auto). `era` is what the
  // gateway is expected to pick; the direct client uses the same era, so the comparison is fair.
  everything: { command: [NODE, `${MOD}/server-everything/dist/index.js`, 'stdio'], era: 'modern' },
  everythingL: { command: [NODE, `${MOD}/server-everything/dist/index.js`, 'stdio'], protocol: 'legacy' },
  evhttp: { url: `http://127.0.0.1:${EV_PORT}/mcp`, era: 'modern' },
  evhttpL: { url: `http://127.0.0.1:${EV_PORT}/mcp`, protocol: 'legacy' },
  filesystem: { command: [NODE, `${MOD}/server-filesystem/dist/index.js`, FS_B], direct: [NODE, `${MOD}/server-filesystem/dist/index.js`, FS_A], era: 'modern' },
  memory: { command: [NODE, `${MOD}/server-memory/dist/index.js`], env: { MEMORY_FILE_PATH: path.join(RUN, 'memB.jsonl') }, directEnv: { MEMORY_FILE_PATH: path.join(RUN, 'memA.jsonl') }, era: 'modern' },
  memoryL: { command: [NODE, `${MOD}/server-memory/dist/index.js`], env: { MEMORY_FILE_PATH: path.join(RUN, 'memLB.jsonl') }, directEnv: { MEMORY_FILE_PATH: path.join(RUN, 'memLA.jsonl') }, protocol: 'legacy' },
  seqthink: { command: [NODE, `${MOD}/server-sequential-thinking/dist/index.js`], env: { DISABLE_THOUGHT_LOGGING: 'true' }, era: 'modern' },
  time: { command: [`${VENV}/mcp-server-time`, '--local-timezone', 'UTC'], era: 'modern' },
  timeL: { command: [`${VENV}/mcp-server-time`, '--local-timezone', 'UTC'], protocol: 'legacy' },
  fetch: { command: [`${VENV}/mcp-server-fetch`, '--ignore-robots-txt'], era: 'modern' },
  // Releases from 2025, before the 2026-07-28 revision: they know only the legacy era.
  evold: { command: [NODE, `${HERE}/node_modules/ev-old/dist/index.js`] },
  memold: { command: [NODE, `${HERE}/node_modules/mem-old/dist/index.js`], env: { MEMORY_FILE_PATH: path.join(RUN, 'memOB.json') }, directEnv: { MEMORY_FILE_PATH: path.join(RUN, 'memOA.json') } },
  timeold: { command: [`${VENV_OLD}/mcp-server-time`, '--local-timezone', 'UTC'] },
  fetchold: { command: [`${VENV_OLD}/mcp-server-fetch`, '--ignore-robots-txt'] },
};
for (const o of Object.values(ORIGINS)) o.era ||= 'legacy';
const directTarget = (n) => { const o = ORIGINS[n]; return o.url ? { url: o.url } : { command: o.direct || o.command, env: o.directEnv || o.env }; };

const ROOT = '<ROOT>'; // replaced by the directory of each side
const EV_PLAN = [
  ['echo', { message: 'héllo "wörld" \\ back slash 🚀 \n line2' }],
  ['get-annotated-message', { messageType: 'error', includeImage: true }],
  ['get-env', {}, 'loose'],
  ['get-header-params', { region: 'eu-west', repeat: 2 }],
  ['get-resource-links', { count: 3 }],
  ['get-resource-reference', { resourceType: 'Text', resourceId: 1 }, 'shape'],
  ['get-structured-content', { location: 'Chicago' }],
  ['get-sum', { a: 2, b: 40 }],
  ['get-sum', { a: 'not-a-number', b: 1 }],
  ['get-tiny-image', {}],
  ['gzip-file-as-resource', { name: 'x.txt.gz', data: 'data:text/plain;base64,aGVsbG8gcGx1Z2NvZGU=', outputType: 'resource' }],
  ['trigger-list-changed', { list: 'prompts' }],
  ['trigger-log-messages', {}],
  ['trigger-resource-update', { uri: 'demo://resource/dynamic/text/1' }],
  ['toggle-simulated-logging', {}, 'shape'],
  ['toggle-simulated-logging', {}, 'shape'],
  ['toggle-subscriber-updates', {}, 'shape'],
  ['toggle-subscriber-updates', {}, 'shape'],
];
const PLANS = {
  everything: EV_PLAN, everythingL: EV_PLAN, evhttp: EV_PLAN, evhttpL: EV_PLAN,
  filesystem: [
    ['list_allowed_directories', {}],
    ['read_file', { path: `${ROOT}/hello.txt` }],
    ['read_text_file', { path: `${ROOT}/lines.txt`, head: 2 }],
    ['read_media_file', { path: `${ROOT}/dot.png` }],
    ['read_multiple_files', { paths: [`${ROOT}/hello.txt`, `${ROOT}/sub/a.md`, `${ROOT}/missing.txt`] }],
    ['write_file', { path: `${ROOT}/new.txt`, content: 'one\ntwo\n' }],
    ['append_file', { path: `${ROOT}/new.txt`, content: 'three\n' }],
    ['edit_file', { path: `${ROOT}/new.txt`, edits: [{ oldText: 'two', newText: 'TWO' }] }],
    ['create_directory', { path: `${ROOT}/d1` }],
    ['copy_file', { source: `${ROOT}/new.txt`, destination: `${ROOT}/d1/copy.txt` }],
    ['move_file', { source: `${ROOT}/new.txt`, destination: `${ROOT}/d1/moved.txt` }],
    ['list_directory', { path: ROOT }],
    ['list_directory_with_sizes', { path: ROOT }],
    ['directory_tree', { path: ROOT }],
    ['search_files', { path: ROOT, pattern: '**/*.txt' }],
    ['get_file_info', { path: `${ROOT}/hello.txt` }, 'shape'],
    ['read_file', { path: '/etc/hosts' }],
  ],
  memory: [
    ['create_entities', { entities: [{ name: 'Ada', entityType: 'person', observations: ['wrote programs'] }, { name: 'Engine', entityType: 'machine', observations: ['analytical'] }] }],
    ['create_relations', { relations: [{ from: 'Ada', to: 'Engine', relationType: 'programs' }] }],
    ['add_observations', { observations: [{ entityName: 'Ada', contents: ['born 1815'] }] }],
    ['read_graph', {}],
    ['search_nodes', { query: 'analytical' }],
    ['open_nodes', { names: ['Ada'] }],
    ['delete_observations', { deletions: [{ entityName: 'Ada', observations: ['born 1815'] }] }],
    ['delete_relations', { relations: [{ from: 'Ada', to: 'Engine', relationType: 'programs' }] }],
    ['delete_entities', { entityNames: ['Ada', 'Engine'] }],
    ['read_graph', {}],
  ],
  seqthink: [['sequentialthinking', { thought: 'One step is enough.', nextThoughtNeeded: false, thoughtNumber: 1, totalThoughts: 1 }, 'shape']],
  time: [
    ['get_current_time', { timezone: 'UTC' }, 'shape'],
    ['convert_time', { source_timezone: 'UTC', time: '12:00', target_timezone: 'Asia/Tokyo' }, 'shape'],
    ['get_time_ago', { timezone: 'UTC', days_ago: 1 }, 'shape'],
    ['get_current_time', { timezone: 'Not/AZone' }],
  ],
  fetch: [
    ['fetch', { url: PAGE }],
    ['fetch', { url: PAGE, raw: true, max_length: 40, start_index: 10 }],
    ['fetch', { url: `http://127.0.0.1:${WEB_PORT}/missing` }],
  ],
};
PLANS.memoryL = PLANS.memold = PLANS.memory; PLANS.timeL = PLANS.timeold = PLANS.time; PLANS.fetchold = PLANS.fetch;
PLANS.evold = [
  ['echo', { message: 'héllo "wörld" \\ 🚀 \n line2' }],
  ['add', { a: 2, b: 40 }],
  ['add', { a: 'not-a-number', b: 1 }],
  ['printEnv', {}, 'loose'],
  ['getTinyImage', {}],
  ['annotatedMessage', { messageType: 'error', includeImage: true }],
  ['getResourceReference', { resourceId: 1 }],
  ['getResourceLinks', { count: 3 }],
  ['structuredContent', { location: 'Chicago' }],
];
const PROGRESS_TOOLS = ['trigger-long-running-operation', 'longRunningOperation'];
const COMPLETE = { 'completable-prompt': ['department', 'E'], complex_prompt: ['style', 'c'] };
const PROMPT_ARGS = { temperature: '0.5', style: 'casual', city: 'Paris', state: 'TX', department: 'Engineering', name: 'Alice', resourceType: 'Text', resourceId: '1', url: PAGE };
const sub = (v, root) => JSON.parse(JSON.stringify(v).replaceAll(ROOT, root));

function seedFs(dir) {
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(path.join(dir, 'sub'), { recursive: true });
  fs.writeFileSync(path.join(dir, 'hello.txt'), 'hello from the interop test\n');
  fs.writeFileSync(path.join(dir, 'lines.txt'), 'l1\nl2\nl3\nl4\n');
  fs.writeFileSync(path.join(dir, 'sub/a.md'), '# A\n');
  fs.writeFileSync(path.join(dir, 'dot.png'), Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==', 'base64'));
  const t = new Date('2026-01-01T00:00:00Z');
  for (const f of ['hello.txt', 'lines.txt', 'sub/a.md', 'dot.png', 'sub']) fs.utimesSync(path.join(dir, f), t, t);
}

/** Arguments for a tool that has no plan: one value for each required property. */
function guessArgs(schema) {
  const out = {};
  for (const k of schema?.required || []) {
    const p = schema.properties?.[k] || {};
    out[k] = p.enum ? p.enum[0] : p.type === 'number' || p.type === 'integer' ? 1 : p.type === 'boolean' ? false : p.type === 'array' ? [] : p.type === 'object' ? {} : 'test';
  }
  return out;
}

// ── main ───────────────────────────────────────────────────────────────────
async function main() {
  if (!fs.existsSync(BIN)) { console.error(`no binary at ${BIN}: run cargo build --release`); process.exit(2); }
  fs.rmSync(RUN, { recursive: true, force: true });
  fs.mkdirSync(RUN, { recursive: true });
  seedFs(FS_A); seedFs(FS_B);
  for (const n of ['time', 'timeL', 'fetch', 'timeold', 'fetchold', 'evold', 'memold']) if (!fs.existsSync(ORIGINS[n].command[0] === NODE ? ORIGINS[n].command[1] : ORIGINS[n].command[0])) { check('SKIP', `origin ${n}`, 'not installed: see README.md'); delete ORIGINS[n]; }

  // A local web page for mcp-server-fetch: no network is needed.
  const web = http.createServer((req, res) => {
    if (req.url === '/page.html') { res.writeHead(200, { 'content-type': 'text/html' }); res.end('<html><head><title>Interop</title></head><body><h1>Interop page</h1><p>The quick brown fox jumps over the lazy dog.</p></body></html>'); }
    else if (req.url === '/robots.txt') { res.writeHead(200, { 'content-type': 'text/plain' }); res.end('User-agent: *\nAllow: /\n'); }
    else { res.writeHead(404, { 'content-type': 'text/plain' }); res.end('not here'); }
  }).listen(WEB_PORT, '127.0.0.1');

  const ev = start(NODE, [`${MOD}/server-everything/dist/index.js`, 'streamableHttp'], { env: { PATH: process.env.PATH, HOME: process.env.HOME, PORT: String(EV_PORT) } });
  if (!(await waitHttp(`http://127.0.0.1:${EV_PORT}/mcp`))) { console.error('server-everything streamableHttp did not start:\n' + ev.log); process.exit(2); }

  // The configuration of the gateway.
  const q = JSON.stringify;
  let cfg = `listen = "127.0.0.1:${GW_PORT}"\ncache_dir = ${q(path.join(RUN, 'cache'))}\n\n`;
  for (const [n, o] of Object.entries(ORIGINS)) {
    cfg += `[servers.${n}]\n` + (o.url ? `url = ${q(o.url)}\n` : `command = ${q(o.command)}\n`);
    if (o.env) cfg += `env = { ${Object.entries(o.env).map(([k, v]) => `${k} = ${q(v)}`).join(', ')} }\n`;
    if (o.protocol) cfg += `protocol = ${q(o.protocol)}\n`;
    cfg += 'timeout = 20\n\n';
  }
  const names = Object.keys(ORIGINS);
  const subNames = ['filesystem', 'time'].filter((n) => ORIGINS[n]);
  cfg += `[endpoints.all]\nservers = ${q(names)}\ntoken = ${q(TOKEN)}\n\n[endpoints.sub]\nservers = ${q(subNames)}\nprefix = false\ntoken = ${q(TOKEN_SUB)}\n`;
  const cfgPath = path.join(RUN, 'plugcode.toml');
  fs.writeFileSync(cfgPath, cfg);

  const gw = start(BIN, ['serve', '-c', cfgPath], { env: { PATH: process.env.PATH, HOME: process.env.HOME } });
  if (!(await waitHttp(`http://127.0.0.1:${GW_PORT}/healthz`))) { console.error('plugcode did not start:\n' + gw.log); process.exit(2); }
  await sleep(700);
  const rss = { idle: rssKb(gw.pid), idleChildren: children(gw.pid).length };
  info(`plugcode ${execFileSync(BIN, ['version']).toString().trim()}; clients: @modelcontextprotocol/sdk ${SDK1} (legacy era), @modelcontextprotocol/client ${SDK2} (modern era), node ${process.version}`);

  // ── authentication ──
  {
    const r = await fetch(`${GW}/all`, { method: 'POST', headers: { 'content-type': 'application/json', authorization: 'Bearer wrong' }, body: '{"jsonrpc":"2.0","id":1,"method":"ping"}' });
    ok(r.status === 401, 'auth: a wrong token gets HTTP 401', `status ${r.status}`);
    let e = null;
    try { const c = await connect(gwTarget('all', TOKEN_SUB)); await c.close(); } catch (x) { e = x; }
    ok(e !== null, 'auth: SDK client with the token of another endpoint cannot connect', 'it connected');
  }

  // ── gateway clients ──
  const G = {};
  for (const era of ['legacy', 'modern']) {
    try { G[era] = await connect(gwTarget(), era); check('PASS', `gateway: ${era} SDK client connects over Streamable HTTP`, ''); }
    catch (e) { check('FAIL', `gateway: ${era} SDK client connects over Streamable HTTP`, String(e?.message ?? e).slice(0, 300)); }
  }
  if (!G.legacy) throw new Error('the legacy client cannot connect to the gateway; nothing else can run');
  info(`gateway to legacy client: protocol ${G.legacy.protocol()}, serverInfo ${short(G.legacy.version())}, capabilities ${JSON.stringify(G.legacy.caps())}`);
  if (G.modern) {
    ok(G.modern.c.getProtocolEra() === 'modern' && G.modern.c.getNegotiatedProtocolVersion() === MODERN, `gateway: v2 client pinned to ${MODERN} negotiates the modern era`, `era ${G.modern.c.getProtocolEra()} version ${G.modern.c.getNegotiatedProtocolVersion()}`);
    try {
      const a = await connect(gwTarget(), 'auto');
      ok(a.c.getProtocolEra() === 'modern', "gateway: v2 client in 'auto' mode picks the modern era", `era ${a.c.getProtocolEra()}`);
      await a.close();
    } catch (e) { check('FAIL', "gateway: v2 client in 'auto' mode picks the modern era", String(e?.message ?? e).slice(0, 200)); }
  }
  const eras = Object.keys(G);
  const gwTools = {};
  for (const era of eras) {
    const r = await G[era].tools();
    gwTools[era] = r.ok?.tools || [];
    ok(!!r.ok, `gateway: tools/list (${era} client)`, r.err?.message);
  }
  if (eras.length === 2) ok(!firstDiff(canon(gwTools.legacy), canon(gwTools.modern)), 'gateway: the legacy client and the modern client see the same tools', firstDiff(canon(gwTools.legacy), canon(gwTools.modern)));
  const gwRes = {}, gwTpl = {}, gwPrompts = {};
  for (const era of eras) {
    gwRes[era] = (await G[era].resources()).ok?.resources || [];
    gwTpl[era] = (await G[era].templates()).ok?.resourceTemplates || [];
    gwPrompts[era] = (await G[era].prompts()).ok?.prompts || [];
  }

  // ── each origin: direct against gateway ──
  const counts = {};
  const allDirectRes = new Map();
  for (const n of Object.keys(ORIGINS)) {
    const o = ORIGINS[n];
    const dEra = o.era;
    let D;
    try { D = await connect(directTarget(n), dEra); } catch (e) { check('FAIL', `${n}: direct connection (${dEra})`, String(e?.message ?? e).slice(0, 200)); continue; }
    const dt = (await D.tools()).ok?.tools || [];
    counts[n] = dt.length;
    info(`${n}: direct ${dEra} client, ${dt.length} tools, capabilities ${JSON.stringify(D.caps())}`);
    const line = gw.log.split('\n').find((l) => l.includes(` ${n}: connected in`)) || '';
    ok(line.includes(`(${dEra} protocol`), `${n}: the gateway talks to this origin in the ${dEra} era (protocol = ${o.protocol || 'auto'})`, line || 'no "connected" line in the gateway log');

    // tools/list
    for (const era of eras) {
      const mine = gwTools[era].filter((t) => t.name.startsWith(`${n}__`)).map((t) => ({ ...t, name: t.name.slice(n.length + 2) }));
      const d = firstDiff(norm(dt), norm(mine));
      ok(!d, `${n}: tools/list equal apart from the prefix (${era} client, ${dt.length} tools)`, d);
    }

    // tools/call: direct once, then through the gateway for each client era
    const plan = PLANS[n] || [];
    const planned = new Set(plan.map((p) => p[0]));
    const direct = [];
    const dRoot = n === 'filesystem' ? FS_A : '';
    for (const [tool, args] of plan) direct.push(dt.some((t) => t.name === tool) ? await D.call(tool, sub(args, dRoot)) : null);
    let dProgress = null;
    const ptool = PROGRESS_TOOLS.find((p) => dt.some((t) => t.name === p));
    if (ptool) {
      let k = 0;
      const r = await D.call(ptool, { duration: 1, steps: 4 }, { onprogress: () => k++ });
      dProgress = { r, k };
    }
    for (const era of eras) {
      if (n === 'filesystem') seedFs(FS_B);
      for (let i = 0; i < plan.length; i++) {
        const [tool, args, mode] = plan[i];
        const label = `${n}: call ${tool}${plan.filter((p) => p[0] === tool).length > 1 ? ` #${plan.slice(0, i + 1).filter((p) => p[0] === tool).length}` : ''} (${era} client)`;
        if (direct[i] === null) { check('SKIP', label, 'the origin does not list this tool'); continue; }
        compare(label, direct[i], await G[era].call(`${n}__${tool}`, sub(args, n === 'filesystem' ? FS_B : '')), mode);
      }
      if (dProgress) {
        let k = 0;
        const t0 = Date.now();
        const r = await G[era].call(`${n}__${ptool}`, { duration: 1, steps: 4 }, { onprogress: () => k++ });
        compare(`${n}: call ${ptool} (${era} client)`, dProgress.r, r);
        // A direct client can lose the last notification when it comes together with the result.
        ok(k > 0 && k >= dProgress.k, `${n}: progress notifications reach the client (${era} client)`, `direct ${dProgress.k} notifications, gateway ${k} in ${Date.now() - t0} ms`);
      }
    }
    for (const t of dt) if (!planned.has(t.name) && t.name !== ptool) check('SKIP', `${n}: call ${t.name}`, 'no plan: see the client-feature section, or no deterministic arguments');

    // prompts
    if (D.caps()?.prompts) {
      const dp = (await D.prompts()).ok?.prompts || [];
      for (const era of eras) {
        const mine = gwPrompts[era].filter((p) => p.name.startsWith(`${n}__`)).map((p) => ({ ...p, name: p.name.slice(n.length + 2) }));
        const d = firstDiff(norm(dp), norm(mine));
        ok(!d, `${n}: prompts/list equal apart from the prefix (${era} client, ${dp.length} prompts)`, d);
        for (const p of dp) {
          const args = Object.fromEntries((p.arguments || []).map((a) => [a.name, PROMPT_ARGS[a.name] ?? 'x']));
          compare(`${n}: prompts/get ${p.name} (${era} client)`, await D.prompt(p.name, args), await G[era].prompt(`${n}__${p.name}`, args), /resource/.test(p.name) ? 'shape' : 'exact');
        }
      }
      const cp = dp.find((p) => COMPLETE[p.name]);
      if (cp && D.caps()?.completions) {
        for (const era of eras) {
          const req = (name) => ({ ref: { type: 'ref/prompt', name }, argument: { name: COMPLETE[cp.name][0], value: COMPLETE[cp.name][1] } });
          compare(`${n}: completion/complete for a prompt argument (${era} client)`, await D.complete(req(cp.name)), await G[era].complete(req(`${n}__${cp.name}`)));
        }
      }
    }

    // resources
    if (D.caps()?.resources) {
      const drr = (await D.resources()).ok;
      const dr = drr?.resources || [];
      if (drr?.pages > 1) info(`${n}: the origin gives resources/list in ${drr.pages} pages; the gateway gives the merged list in one page`);
      const dtp = (await D.templates()).ok?.resourceTemplates || [];
      for (const r of dr) if (!allDirectRes.has(r.uri)) allDirectRes.set(r.uri, n);
      for (const era of eras) {
        const missing = dr.filter((r) => !gwRes[era].some((g) => !firstDiff(norm(r), norm(g))));
        ok(missing.length === 0, `${n}: resources/list entries are in the gateway list, unchanged (${era} client, ${dr.length} resources)`, `missing or changed: ${missing.slice(0, 3).map((r) => r.uri).join(', ')}`);
        const tmiss = dtp.filter((r) => !gwTpl[era].some((g) => !firstDiff(norm(r), norm(g))));
        ok(tmiss.length === 0, `${n}: resources/templates/list entries are in the gateway list, unchanged (${era} client, ${dtp.length} templates)`, `missing or changed: ${tmiss.slice(0, 3).map((r) => r.uriTemplate).join(', ')}`);
        // The gateway routes a URI to the first server that has it, so only that server is compared.
        const reads = dr.filter((r) => allDirectRes.get(r.uri) === n).slice(0, 6).map((r) => [r.uri, r.uri, 'exact']);
        if (dtp.some((t) => t.uriTemplate.startsWith('demo://resource/dynamic/text/')) && n === 'everything') {
          reads.push(['demo://resource/dynamic/text/7', 'demo://resource/dynamic/text/7', 'shape'], ['demo://resource/dynamic/blob/2', 'demo://resource/dynamic/blob/2', 'shape'], ['demo://resource/dynamic/text/not-a-number', 'demo://resource/dynamic/text/not-a-number', 'exact']);
        }
        if (n === 'evold') reads.push(['test://static/resource/55', 'test://static/resource/55', 'exact'], ['test://static/resource/100', 'test://static/resource/100', 'exact']);
        if (n === 'filesystem') reads.push([`file://${FS_A}/hello.txt`, `file://${FS_B}/hello.txt`, 'exact']);
        for (const [du, gu, mode] of reads) compare(`${n}: resources/read ${du.replace(FS_A, '<ROOT>').slice(0, 60)} (${era} client)`, await D.read(du), await G[era].read(gu), mode);
        if (n === 'everything' && D.caps()?.completions && dtp.length) {
          const req = { ref: { type: 'ref/resource', uri: 'demo://resource/dynamic/text/{resourceId}' }, argument: { name: 'resourceId', value: '1' } };
          compare(`${n}: completion/complete for a resource template (${era} client)`, await D.complete(req), await G[era].complete(req));
        }
      }
    }
    await D.close();
  }
  for (const era of eras) {
    ok(gwRes[era].length === allDirectRes.size, `gateway: resources/list has each URI once (${era} client)`, `gateway ${gwRes[era].length}, distinct URIs at the origins ${allDirectRes.size}`);
    const keys = gwTpl[era].map((t) => JSON.stringify(canon(t)));
    const dup = keys.length - new Set(keys).size;
    if (dup && era === 'legacy') info(`gateway: resources/templates/list has ${keys.length} entries, ${dup} are exact duplicates (the same server-everything is behind 4 names in this test; resources are merged by URI, templates are not)`);
  }

  // ── errors and small protocol points ──
  for (const era of eras) {
    const r = await G[era].call('everything__no-such-tool', {});
    ok(!!r.err || r.ok?.isError === true, `gateway: an unknown tool gives an error (${era} client)`, short(r.ok));
    if (r.err) info(`unknown tool through the gateway (${era} client): code ${r.err.code}, "${r.err.message.slice(0, 100)}"`);
    const rr = await G[era].read('nothing://here');
    ok(!!rr.err, `gateway: an unknown resource gives an error (${era} client)`, short(rr.ok));
    if (rr.err) info(`unknown resource through the gateway (${era} client): code ${rr.err.code}, "${rr.err.message.slice(0, 100)}"`);
  }
  {
    const p = await G.legacy.ping();
    ok(!!p.ok, 'gateway: ping (legacy client)', p.err?.message);
    const t0 = Date.now();
    const rs = await Promise.all(Array.from({ length: 40 }, (_, i) => G.legacy.call('everything__get-sum', { a: i, b: 1 })));
    const bad = rs.filter((r, i) => r.ok?.content?.[0]?.text !== `The sum of ${i} and 1 is ${i + 1}.`).length;
    ok(bad === 0, 'gateway: 40 concurrent calls each get their own answer', `${bad} wrong answers; first: ${short(rs[0])}`);
    info(`40 concurrent calls through the gateway: ${Date.now() - t0} ms`);
    const big = 'x'.repeat(1_000_000);
    const r = await G.legacy.call('everything__echo', { message: big });
    ok(r.ok?.content?.[0]?.text === `Echo: ${big}`, 'gateway: a 1 MB argument and answer pass unchanged', short(r));
  }
  {
    // list_changed: the origin announces it; the client of the gateway must hear it on its GET stream.
    let heard = 0;
    G.legacy.c.setNotificationHandler(ToolListChangedNotificationSchema, () => { heard++; });
    await sleep(300);
    await G.legacy.call('everything__trigger-list-changed', { list: 'tools' });
    const t0 = Date.now();
    while (!heard && Date.now() - t0 < 4000) await sleep(50);
    ok(heard > 0, 'gateway: notifications/tools/list_changed of an origin reaches a legacy client', 'no notification in 4 s');
    if (heard) info(`tools/list_changed arrived ${Date.now() - t0} ms after the call returned`);
  }

  // ── second endpoint ──
  for (const era of ['legacy', 'modern']) {
    try {
      const S = await connect(gwTarget('sub', TOKEN_SUB), era);
      const st = (await S.tools()).ok?.tools || [];
      let want = [];
      for (const n of subNames) { const D = await connect(directTarget(n)); want.push(...((await D.tools()).ok?.tools || [])); await D.close(); }
      const d = firstDiff(norm(want), norm(st));
      ok(!d, `endpoint sub (prefix = false): exactly the tools of ${subNames.join(' + ')}, with the names of the origin (${era} client, ${want.length} tools)`, d);
      const r = await S.call('read_file', { path: `${FS_B}/hello.txt` });
      ok(r.ok?.content?.[0]?.text?.includes('hello from the interop test'), `endpoint sub: call read_file (${era} client)`, short(r));
      const x = await S.call('everything__echo', { message: 'x' });
      ok(!!x.err || x.ok?.isError, `endpoint sub: a tool of another endpoint does not exist (${era} client)`, short(x.ok));
      await S.close();
    } catch (e) { check('FAIL', `endpoint sub (${era} client)`, String(e?.message ?? e).slice(0, 200)); }
  }

  // ── tools that need sampling / elicitation / roots ──
  await clientFeatures(gwTools.legacy);

  // ── legacy SSE transport class ──
  {
    const t0 = Date.now();
    const c = new C1({ name: 'interop-sse', version: SDK1 }, { capabilities: {} });
    const h = { Authorization: `Bearer ${TOKEN}` };
    const t = new Sse1(new URL(`${GW}/all`), { requestInit: { headers: h }, eventSourceInit: { fetch: (u, i) => { const hd = new Headers(i?.headers); hd.set('Authorization', h.Authorization); return fetch(u, { ...i, headers: hd }); } } });
    let res;
    // The SDK waits for the `endpoint` event with no time limit of its own.
    const limit = new Promise((_, rej) => setTimeout(() => rej(new Error('the GET stream opened, but no `endpoint` event came in 5 s (the SDK waits for ever)')), 5000));
    try { await Promise.race([c.connect(t), limit]); res = `connected; ${(await c.listTools()).tools.length} tools`; }
    catch (e) { res = `no: ${String(e?.message ?? e).slice(0, 160)}`; }
    const ms = Date.now() - t0;
    try { await c.close(); } catch {}
    if (res.startsWith('connected')) check('PASS', 'SDK SSEClientTransport (HTTP+SSE of 2024-11-05) against the gateway', res);
    else { check('SKIP', 'SDK SSEClientTransport (HTTP+SSE of 2024-11-05) against the gateway', `not supported by the gateway: ${res} after ${ms} ms`); }
  }

  // ── plugcode stdio ──
  for (const era of ['legacy', 'modern', 'auto']) {
    const label = `plugcode stdio all (${era === 'legacy' ? 'v1 SDK' : `v2 SDK, ${era}`} stdio client)`;
    let S;
    try { S = await connect({ command: [BIN, 'stdio', 'all', '-c', cfgPath] }, era); }
    catch (e) { check('FAIL', `${label}: connect`, String(e?.message ?? e).slice(0, 240)); continue; }
    if (era !== 'legacy') info(`${label}: era ${S.c.getProtocolEra()}, version ${S.c.getNegotiatedProtocolVersion()}`);
    const st = (await S.tools()).ok?.tools || [];
    const d = firstDiff(norm(gwTools.legacy), norm(st));
    ok(!d, `${label}: tools/list equal to the HTTP endpoint (${st.length} tools)`, d);
    const r = await S.call('everything__get-sum', { a: 2, b: 40 });
    ok(r.ok?.content?.[0]?.text === 'The sum of 2 and 40 is 42.', `${label}: call everything__get-sum`, short(r));
    let k = 0;
    const lr = await S.call('everything__trigger-long-running-operation', { duration: 1, steps: 4 }, { onprogress: () => k++ });
    ok(!!lr.ok && k > 0, `${label}: progress notifications`, `${k} notifications; ${short(lr)}`);
    const rd = await S.read('demo://resource/dynamic/text/3');
    ok(!!rd.ok, `${label}: resources/read`, short(rd));
    const pg = await S.ping();
    if (era === 'legacy') ok(!!pg.ok, `${label}: ping`, short(pg));
    await S.close();
  }

  // ── official Python SDK ──
  const py = `${VENV}/python`;
  if (fs.existsSync(py)) {
    const pyVer = spawnSync(py, ['-c', 'import importlib.metadata as m; print(m.version("mcp"))']).stdout.toString().trim();
    const runs = [['http legacy', ['http', `${GW}/all`, TOKEN, 'legacy']], ['http auto', ['http', `${GW}/all`, TOKEN, 'auto']], [`http ${MODERN}`, ['http', `${GW}/all`, TOKEN, MODERN]], ['stdio legacy', ['stdio', 'legacy', BIN, 'stdio', 'all', '-c', cfgPath]], ['stdio auto', ['stdio', 'auto', BIN, 'stdio', 'all', '-c', cfgPath]]];
    const ref = {
      sum: (await G.legacy.call('everything__get-sum', { a: 2, b: 40 })).ok,
      echo: (await G.legacy.call('everything__echo', { message: 'py é 🚀' })).ok,
      structured: (await G.legacy.call('everything__get-structured-content', { location: 'Chicago' })).ok,
      prompt: (await G.legacy.prompt('everything__args-prompt', { city: 'Paris', state: 'TX' })).ok,
    };
    for (const [label, args] of runs) {
      const name = `python mcp ${pyVer} (${label})`;
      const p = spawnSync(py, [path.join(HERE, 'py_client.py'), ...args], { timeout: 90000, env: { PATH: process.env.PATH, HOME: process.env.HOME } });
      let o;
      try { o = JSON.parse(p.stdout.toString()); } catch {
        const err = p.stderr.toString().trim().split('\n').filter((l) => !/^\s*(\||\+)/.test(l) || /Error|error/.test(l));
        check('FAIL', `${name}: runs to the end`, (p.error ? String(p.error) + ' ' : '') + err.slice(-3).join(' | ').slice(0, 500));
        if (VERBOSE) console.log(p.stderr.toString());
        continue;
      }
      info(`${name}: protocol ${o.protocol}, server ${short(o.server)}`);
      ok(!firstDiff(gwTools.legacy.map((t) => t.name), o.tools), `${name}: tools/list has the same ${o.tools.length} names`, firstDiff(gwTools.legacy.map((t) => t.name), o.tools));
      for (const k of ['sum', 'echo', 'structured', 'prompt']) {
        // The Python models write the default `isError: false`; the TypeScript client leaves it out.
        const py0 = (v) => { const x = { ...noEra(canon(v)) }; if (x.isError === false) delete x.isError; return x; };
        const d = firstDiff(py0(ref[k]), py0(o[k]));
        ok(!d, `${name}: ${k} result equal to the TypeScript client`, d);
      }
      ok(o.progress > 0 && !o.long.isError, `${name}: long-running tool with progress`, `${o.progress} notifications`);
      ok(o.read?.contents?.length === 1 && o.resources > 0 && o.prompts.length > 0, `${name}: prompts/list, resources/list, resources/read`, short(o.read));
      ok(/rror/.test(o.unknown), `${name}: an unknown tool raises an error`, o.unknown);
    }
  } else check('SKIP', 'python SDK', 'no .venv: see README.md');

  // ── MCP Inspector CLI ──
  {
    const cli = path.join(MOD, 'inspector/clients/launcher/build/index.js');
    const base = ['--cli', `${GW}/all`, '--transport', 'http', '--header', `Authorization: Bearer ${TOKEN}`];
    const insp = (extra) => spawnSync(NODE, [cli, ...base, ...extra], { timeout: 60000, env: { PATH: process.env.PATH, HOME: path.join(RUN, 'home') } });
    if (!fs.existsSync(cli)) check('SKIP', 'MCP Inspector CLI', 'not installed');
    else {
      const ver = JSON.parse(fs.readFileSync(path.join(MOD, 'inspector/package.json'))).version;
      const a = insp(['--method', 'tools/list']);
      let n = -1;
      try { n = JSON.parse(a.stdout.toString()).tools.length; } catch {}
      ok(n === gwTools.legacy.length, `MCP Inspector CLI ${ver}: tools/list has ${gwTools.legacy.length} tools`, `got ${n}; ${a.stderr.toString().slice(0, 300)}`);
      const b = insp(['--method', 'tools/call', '--tool-name', 'everything__get-sum', '--tool-arg', 'a=2', 'b=40']);
      let text = '';
      try { text = JSON.parse(b.stdout.toString()).content[0].text; } catch {}
      ok(text === 'The sum of 2 and 40 is 42.', `MCP Inspector CLI ${ver}: tools/call everything__get-sum`, `${b.stdout.toString().slice(0, 200)} ${b.stderr.toString().slice(0, 300)}`);
      const c = insp(['--method', 'resources/read', '--uri', 'demo://resource/dynamic/text/1']);
      ok(c.status === 0 && /contents/.test(c.stdout.toString()), `MCP Inspector CLI ${ver}: resources/read`, `${c.stdout.toString().slice(0, 200)} ${c.stderr.toString().slice(0, 300)}`);
    }
  }

  // ── memory ──
  rss.after = rssKb(gw.pid);
  const kids = children(gw.pid);
  info(`RSS gateway: ${(rss.idle / 1024).toFixed(1)} MB idle before any call (${rss.idleChildren} origin processes), ${(rss.after / 1024).toFixed(1)} MB after all checks (${kids.length} origin processes)`);
  let total = 0;
  for (const k of kids) {
    const pids = tree(k);
    const kb = pids.reduce((s, p) => s + rssKb(p), 0);
    total += kb;
    const cmd = ps(k).replace(/^\d+\s+/, '');
    const n = Object.entries(ORIGINS).filter(([, o]) => o.command && cmd.endsWith(o.command.slice(o.command[0] === NODE ? 1 : 0).join(' '))).map(([k]) => k).join(' or ') || cmd.slice(0, 80);
    info(`RSS origin ${n}: ${(kb / 1024).toFixed(1)} MB (${pids.length} process${pids.length > 1 ? 'es' : ''})`);
  }
  info(`RSS origin server-everything streamableHttp (started by the test, used as evhttp and evhttpL): ${(rssKb(ev.pid) / 1024).toFixed(1)} MB`);
  info(`RSS total of the origin processes of the gateway: ${(total / 1024).toFixed(1)} MB; the gateway itself: ${(rss.after / 1024).toFixed(1)} MB`);
  for (const l of gw.log.split('\n').filter((l) => /connected in/.test(l))) info(`gateway log: ${l.trim()}`);

  // ── shutdown ──
  for (const c of Object.values(G)) await c.close();
  const all = kids.flatMap(tree);
  gw.kill('SIGTERM');
  await new Promise((r) => { gw.once('exit', r); setTimeout(r, 5000); });
  await sleep(1200);
  const left = all.filter((p) => ps(p) !== '');
  ok(gw.exitCode !== null || gw.signalCode !== null, 'gateway: stops on SIGTERM', 'still running after 5 s');
  ok(left.length === 0, 'gateway: its origin processes stop with it', `${left.length} still run: ${left.map((p) => ps(p).slice(0, 80)).join(' ; ')}`);
  for (const p of left) try { process.kill(p, 'SIGKILL'); } catch {}
  const strange = gw.log.split('\n').filter((l) => /panic|RUST_BACKTRACE/.test(l));
  ok(strange.length === 0, 'gateway: no panic in its log', strange.slice(0, 2).join(' | '));
  fs.writeFileSync(path.join(RUN, 'gateway.log'), gw.log);
  if (VERBOSE) console.log(gw.log);
  web.close();
}

/** Tools of server-everything that need a client feature: what does the gateway do with them? */
async function clientFeatures(gwList) {
  const extra = {
    sampleLLM: { prompt: 'Say hi', maxTokens: 20 },
    'trigger-sampling-request': { prompt: 'Say hi', maxTokens: 20 },
    'trigger-sampling-request-async': { prompt: 'Say hi', maxTokens: 20 },
    'simulate-research-query': { topic: 'interop', ambiguous: false },
  };
  for (const n of ['everything', 'everythingL', 'evhttp', 'evhttpL', 'evold']) {
    if (!ORIGINS[n]) continue;
    const dEra = ORIGINS[n].era;
    let bare, full;
    try { bare = await connect(directTarget(n), dEra); full = await connect(directTarget(n), dEra, { caps: true, timeout: 20000 }); }
    catch (e) { check('FAIL', `client features, ${n}: direct connection`, String(e?.message ?? e).slice(0, 200)); continue; }
    const bt = new Set(((await bare.tools()).ok?.tools || []).map((t) => t.name));
    const ft = (await full.tools()).ok?.tools || [];
    const gated = ft.filter((t) => !bt.has(t.name));
    const want = ft.filter((t) => /sampl|elicit|roots|research/i.test(t.name));
    info(`client features, ${n} (${dEra}): a direct client with sampling+elicitation+roots sees ${ft.length} tools, a client with no capabilities sees ${bt.size}; hidden without capabilities: ${gated.map((t) => t.name).join(', ') || 'none'}`);
    const listed = want.filter((t) => gwList.some((g) => g.name === `${n}__${t.name}`)).map((t) => t.name);
    info(`client features, ${n}: of ${want.length} such tools the gateway lists ${listed.length}${listed.length ? ': ' + listed.join(', ') : ''}`);
    for (const gEra of ['legacy', 'modern']) {
      let g;
      try { g = await connect(gwTarget(), gEra, { caps: true, timeout: 45000 }); } catch { continue; }
      for (const t of want) {
        const args = extra[t.name] || guessArgs(t.inputSchema);
        const before = { ...full.seen };
        let t0 = Date.now();
        const d = gEra === 'legacy' ? await full.call(t.name, args) : null;
        const dms = Date.now() - t0;
        const used = Object.keys(before).filter((k) => full.seen[k] > before[k]);
        t0 = Date.now();
        const r = await g.call(`${n}__${t.name}`, args);
        const ms = Date.now() - t0;
        const hung = ms >= 10000;
        const what = r.err ? `error ${r.err.code} "${r.err.message.slice(0, 110)}"` : `${r.ok.isError ? 'isError result' : 'result'} ${short(r.ok.content?.[0]?.text ?? r.ok)}`;
        const directWhat = d ? ` | direct with capabilities: ${d.err ? `error ${d.err.code}` : d.ok.isError ? 'isError' : 'ok'} in ${dms} ms${used.length ? `, client handled ${used.join('+')}` : ''}` : '';
        const handled = Object.entries(g.seen).filter(([, v]) => v > 0).map(([k]) => k);
        check(hung ? 'FAIL' : 'PASS', `client features, ${n}: ${t.name} through the gateway answers in less than 10 s (${gEra} client)`, `${ms} ms: ${what}${handled.length ? ` [gateway client handled: ${handled.join('+')}]` : ''}${directWhat}`);
        for (const k of Object.keys(g.seen)) g.seen[k] = 0;
      }
      await g.close();
    }
    await bare.close(); await full.close();
  }
}

let code = 0;
try { await main(); } catch (e) { console.error('the test stopped:', e); code = 2; }
killAll();
console.log(`\nSUMMARY  PASS ${tally.PASS}  FAIL ${tally.FAIL}  SKIP ${tally.SKIP}`);
for (const f of failures) console.log(`  FAIL ${f}`);
await sleep(300);
process.exit(code || (tally.FAIL ? 1 : 0));
