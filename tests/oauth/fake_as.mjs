// A fake authorization server for tests/e2e.py. It is not an OAuth server: it only
// publishes metadata and keys, and signs the tokens that a test asks for.
//
//   node tests/oauth/fake_as.mjs <port>
//
// GET  /.well-known/oauth-authorization-server   metadata (issuer, jwks_uri)
// GET  /jwks                                     the published keys
// GET  /stats                                    {"jwks": <number of key fetches>}
// POST /publish {"kid": "k2"}                    publish one more key
// POST /sign {"claims": {...}, "header": {...}, "key": "k1"}   a signed token
import crypto from 'node:crypto';
import http from 'node:http';

const port = Number(process.argv[2]);
const issuer = `http://127.0.0.1:${port}`;
const keys = {
  k1: { alg: 'ES256', ...crypto.generateKeyPairSync('ec', { namedCurve: 'P-256' }) },
  r1: { alg: 'RS256', ...crypto.generateKeyPairSync('rsa', { modulusLength: 2048 }) },
  k2: { alg: 'ES256', ...crypto.generateKeyPairSync('ec', { namedCurve: 'P-256' }) },
  other: { alg: 'ES256', ...crypto.generateKeyPairSync('ec', { namedCurve: 'P-256' }) },
};
const published = new Set(['k1', 'r1']);
let fetches = 0;

const b64 = v => Buffer.from(JSON.stringify(v)).toString('base64url');
function sign(claims, header, kid) {
  const k = keys[kid];
  const h = b64({ alg: k.alg, typ: 'at+jwt', kid, ...header });
  const p = b64(claims);
  const opts = k.alg === 'ES256' ? { key: k.privateKey, dsaEncoding: 'ieee-p1363' } : { key: k.privateKey };
  return `${h}.${p}.${crypto.sign('sha256', Buffer.from(`${h}.${p}`), opts).toString('base64url')}`;
}

const send = (res, status, body) => {
  res.writeHead(status, { 'content-type': 'application/json' });
  res.end(JSON.stringify(body));
};

http.createServer((req, res) => {
  let data = '';
  req.on('data', c => (data += c));
  req.on('end', () => {
    const body = data ? JSON.parse(data) : {};
    if (req.url === '/.well-known/oauth-authorization-server') return send(res, 200, { issuer, jwks_uri: `${issuer}/jwks` });
    if (req.url === '/jwks') {
      fetches++;
      return send(res, 200, { keys: [...published].map(kid => ({ ...keys[kid].publicKey.export({ format: 'jwk' }), kid, alg: keys[kid].alg, use: 'sig' })) });
    }
    if (req.url === '/stats') return send(res, 200, { jwks: fetches });
    if (req.url === '/publish') {
      published.add(body.kid);
      return send(res, 200, { ok: true });
    }
    if (req.url === '/sign') return send(res, 200, { token: sign(body.claims, body.header || {}, body.key || 'k1') });
    send(res, 404, { error: 'not found' });
  });
}).listen(port, '127.0.0.1', () => console.log('ready'));
