import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import { CHAINS } from './chains.mjs';
import { validLink } from './evm-crypto.mjs';
import { grantAccount } from './rsc.mjs';
import { isHash, PAY_CUTOFF } from './verifier.mjs';

const SESSION_TTL = 10 * 60_000;
const MAX_SESSIONS = 2000;
const isAddr = (a) => typeof a === 'string' && /^0x[0-9a-f]{40}$/.test(a);

class HttpError extends Error {
  constructor(status, code) {
    super(code);
    this.status = status;
  }
}
const fail = (status, code) => {
  throw new HttpError(status, code);
};

const STATIC = {
  '/': ['index.html', 'text/html; charset=utf-8'],
  '/app.js': ['app.js', 'text/javascript; charset=utf-8'],
  '/style.css': ['style.css', 'text/css; charset=utf-8'],
};
const files = Object.fromEntries(
  Object.entries(STATIC).map(([p, [f, type]]) => [p, { type, body: fs.readFileSync(new URL(`../public/${f}`, import.meta.url)) }]),
);
const SECURITY = {
  'content-security-policy': "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
  'x-content-type-options': 'nosniff',
  'referrer-policy': 'no-referrer',
  'x-frame-options': 'DENY',
  'cache-control': 'no-store',
};

async function readJson(req) {
  let size = 0;
  const parts = [];
  for await (const c of req) {
    size += c.length;
    if (size > 4096) fail(413, 'too_large');
    parts.push(c);
  }
  try {
    const v = JSON.parse(Buffer.concat(parts).toString('utf8') || '{}');
    if (v && typeof v === 'object' && !Array.isArray(v)) return v;
  } catch {
    /* abajo */
  }
  return fail(400, 'bad_json');
}

export function createServer(verifier, { trustProxy = true, wake = () => {}, perMinute = 120 } = {}) {
  const sessions = new Map();
  const limits = new Map();
  const cache = new Map();

  const sweep = setInterval(() => {
    const now = Date.now();
    for (const [k, s] of sessions) if (s.exp < now) sessions.delete(k);
    for (const [k, l] of limits) if (l.exp < now) limits.delete(k);
    for (const [k, c] of cache) if (c.exp < now) cache.delete(k);
  }, 30_000);
  sweep.unref();

  function limit(key, max) {
    const now = Date.now();
    let l = limits.get(key);
    if (!l || l.exp < now) {
      if (limits.size > 50_000) limits.clear();
      l = { n: 0, exp: now + 60_000 };
      limits.set(key, l);
    }
    l.n += 1;
    if (l.n > max) fail(429, 'rate_limited');
  }

  /** Lectura con caché corta: el nodo limita las consultas por minuto. */
  function trade(id) {
    const hit = cache.get(id);
    if (hit && hit.exp > Date.now()) return hit.p;
    limit('rsc', 40);
    const p = verifier.q({ trade: { trade_id: id } }).catch((err) => {
      cache.delete(id);
      if (err.transient || /rate/.test(err.message)) fail(503, 'unavailable');
      fail(404, 'not_found');
    });
    cache.set(id, { p, exp: Date.now() + 6000 });
    return p;
  }

  function session(id) {
    const s = sessions.get(id);
    if (!s || s.exp < Date.now()) fail(404, 'session_expired');
    return s;
  }

  function view(t) {
    const asset = verifier.assets.get(t.asset) ?? null;
    const chain = CHAINS[t.chain_id];
    const rec = verifier.store.peek(t.id);
    let progress = verifier.status.get(t.id) ?? { state: 'waiting' };
    if (t.status !== 'open') progress = { state: t.status, tx_hash: t.tx_hash };
    else if (progress.state === 'waiting' && rec?.hashes.length) progress = { state: 'pending', tx_hash: rec.hashes[0].hash };
    return {
      id: t.id,
      status: t.status,
      chain_id: t.chain_id,
      chain: chain ? { name: chain.name, native: chain.native, explorer: chain.explorer, rpc: chain.rpcs[0] } : null,
      asset,
      payer: t.payer,
      payee: t.payee,
      amount: t.amount,
      fee: t.fee,
      pay_amount: t.pay_amount,
      pay_deadline: t.pay_deadline,
      pay_until: t.pay_deadline - PAY_CUTOFF,
      now: verifier.now(),
      blocker: verifier.payBlocker(t),
      progress,
    };
  }

  async function route(req, path, ip) {
    const { method } = req;
    if (method === 'GET' && path === '/api/health') return verifier.health();

    if (method === 'POST' && path === '/api/sessions') {
      limit(`new:${ip}`, 10);
      if (!verifier.contract) fail(503, 'unavailable');
      const { account } = await readJson(req);
      if (typeof account !== 'string' || !/^[0-9a-f]{64}$/.test(account)) fail(400, 'bad_account');
      if (sessions.size >= MAX_SESSIONS) fail(503, 'busy');
      const id = crypto.randomBytes(16).toString('hex');
      sessions.set(id, { account, exp: Date.now() + SESSION_TTL, link: null });
      return { id, contract: verifier.contract };
    }

    let m = /^\/api\/sessions\/([0-9a-f]{32})$/.exec(path);
    if (m) {
      const s = session(m[1]);
      if (method === 'GET') return { account: s.account, contract: verifier.contract, link: s.link };
      if (method === 'POST') {
        limit(`sig:${ip}`, 10);
        const body = await readJson(req);
        const wallet = String(body.wallet ?? '').toLowerCase();
        const proof = String(body.proof ?? '').toLowerCase();
        if (!isAddr(wallet)) fail(400, 'bad_wallet');
        if (s.link) fail(409, 'already_linked');
        if (!validLink({ contract: verifier.contract, account: s.account, wallet, proof })) fail(400, 'bad_signature');
        s.link = { wallet, proof };
        return { ok: true };
      }
    }

    m = /^\/api\/trades\/(\d{1,12})(?:\/(intent|cancel|payment))?$/.exec(path);
    if (m) {
      const id = Number(m[1]);
      if (!verifier.contract || id < 1) fail(404, 'not_found');
      if (method === 'GET' && !m[2]) return view(await trade(id));
      if (method === 'POST' && m[2]) {
        const body = await readJson(req);
        // Se comprueba la firma antes de consultar el nodo.
        const who = grantAccount(body.grant, verifier.contract, id, verifier.now());
        if (!who) fail(401, 'bad_grant');
        const t = await trade(id);
        if (t.buyer !== who) fail(403, 'forbidden');
        if (m[2] === 'intent') {
          const r = verifier.beginPayment(t);
          if (r.error) fail(409, r.error);
          return r;
        }
        if (m[2] === 'cancel') {
          verifier.cancelPayment(t, body.intent);
          return { ok: true };
        }
        const hash = String(body.tx_hash ?? '').toLowerCase();
        if (!isHash(hash)) fail(400, 'bad_hash');
        if (t.status !== 'open') fail(409, 'closed');
        verifier.submitHash(t, hash);
        wake();
        return { ok: true };
      }
    }
    return fail(404, 'not_found');
  }

  const server = http.createServer(async (req, res) => {
    const send = (status, body, type = 'application/json; charset=utf-8') => {
      res.writeHead(status, {
        ...SECURITY,
        'content-type': type,
        'access-control-allow-origin': '*',
        'access-control-allow-methods': 'GET, POST, OPTIONS',
        'access-control-allow-headers': 'content-type',
      });
      res.end(Buffer.isBuffer(body) ? body : JSON.stringify(body));
    };
    try {
      const url = new URL(req.url, 'http://x');
      if (url.pathname === '/p2p-auto') {
        res.writeHead(308, { location: `/p2p-auto/${url.search}` });
        return res.end();
      }
      const path = url.pathname.replace(/^\/p2p-auto(?=\/)/, '');
      if (req.method === 'OPTIONS') return send(204, Buffer.alloc(0));
      if (req.method === 'GET' && Object.hasOwn(files, path)) return send(200, files[path].body, files[path].type);
      const fwd = trustProxy ? String(req.headers['x-forwarded-for'] ?? '').split(',').pop().trim() : '';
      const ip = fwd || req.socket.remoteAddress;
      limit(`ip:${ip}`, perMinute);
      send(200, await route(req, path, ip));
    } catch (err) {
      if (err instanceof HttpError) return send(err.status, { error: err.message });
      console.error('http:', err.message);
      send(500, { error: 'internal' });
    }
  });
  server.requestTimeout = 15_000;
  server.headersTimeout = 10_000;
  server.on('close', () => clearInterval(sweep));
  return server;
}
