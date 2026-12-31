import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import crypto from 'node:crypto';
import { keccak256, linkMessage, recoverDigestSigner, recoverPersonalSigner, signForTest } from '../src/evm-crypto.mjs';
import { EvmChain, hex, TRANSFER_TOPIC } from '../src/evm.mjs';
import { grantAccount, signGrant, signerFromSeed } from '../src/rsc.mjs';
import { createServer } from '../src/server.mjs';
import { Store } from '../src/store.mjs';
import { Verifier } from '../src/verifier.mjs';

const CONTRACT = 'c0'.repeat(32);
const TOKEN = `0x${'ee'.repeat(20)}`;
const PAYEE = `0x${'51'.repeat(20)}`;
const TABLE = [
  { id: 'usdt', chain_id: 56, token: TOKEN, decimals: 6, symbol: 'USDT' },
  { id: 'bnb', chain_id: 56, token: null, decimals: 18, symbol: 'BNB' },
];
const buyer = signerFromSeed(Buffer.alloc(32, 7));
const verifierKey = signerFromSeed(Buffer.alloc(32, 9));
const topic = (a) => `0x${a.slice(2).padStart(64, '0')}`;
const h32 = (n) => `0x${n.toString(16).padStart(64, '0')}`;

function link(account = buyer.hex, priv = 1234567n) {
  const { wallet } = signForTest('x', priv, 99n);
  const { signature } = signForTest(linkMessage({ contract: CONTRACT, account, wallet }), priv, 4242n);
  return { wallet, proof: signature };
}
const LINK = link();

test('keccak y recuperación de firma', () => {
  assert.equal(`0x${keccak256('Transfer(address,address,uint256)').toString('hex')}`, TRANSFER_TOPIC);
  assert.equal(keccak256('').toString('hex'), 'c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470');
  // Vector conocido: clave privada 1.
  assert.equal(signForTest('x', 1n, 5n).wallet, '0x7e5f4552091a69125d5dfcb7b8c2659029395bdf');

  // Firma generada por OpenSSL, independiente de esta implementación.
  const { privateKey, publicKey } = crypto.generateKeyPairSync('ec', { namedCurve: 'secp256k1' });
  const jwk = publicKey.export({ format: 'jwk' });
  const pub = Buffer.concat([Buffer.from(jwk.x, 'base64url'), Buffer.from(jwk.y, 'base64url')]);
  const addr = `0x${keccak256(pub).subarray(12).toString('hex')}`;
  const raw = crypto.sign('sha256', Buffer.from('abc'), { key: privateKey, dsaEncoding: 'ieee-p1363' }).toString('hex');
  const digest = crypto.createHash('sha256').update('abc').digest();
  assert.ok(['1b', '1c'].some((v) => recoverDigestSigner(digest, `0x${raw}${v}`) === addr));
  const long = 'm'.repeat(300);
  const l = signForTest(long, 77n, 1234n);
  assert.equal(recoverPersonalSigner(long, l.signature), l.wallet);
  assert.equal(recoverPersonalSigner('x', `0x${'00'.repeat(65)}`), null);
  assert.equal(recoverPersonalSigner('x', '0x12'), null);
});

test('la página puente firma el mismo mensaje', () => {
  const src = fs.readFileSync(new URL('../public/app.js', import.meta.url), 'utf8');
  const expr = /var text = ([\s\S]*?\.join\('\\n'\));/.exec(src)[1];
  const text = vm.runInNewContext(expr, { s: { contract: CONTRACT, account: buyer.hex }, wallet: LINK.wallet });
  assert.equal(text, linkMessage({ contract: CONTRACT, account: buyer.hex, wallet: LINK.wallet }));
});

/** Cadena EVM simulada: un bloque cada 2 segundos. */
function fakeEvm() {
  const c = { t0: 1_000_000, head: 100, txs: new Map(), n: 0, noLogs: false, noHistory: false };
  const time = (b) => c.t0 + b * 2;
  c.time = time;
  c.pay = ({ from = LINK.wallet, to = PAYEE, amount = 1000n, token = TOKEN, status = '0x1', block = c.head } = {}) => {
    const hash = h32(++c.n);
    const blockHash = h32(1e6 + block);
    const tx = { hash, from, to: token ?? to, value: token ? '0x0' : hex(amount), blockHash };
    const logs = token ? [{ address: token, topics: [TRANSFER_TOPIC, topic(from), topic(to)], data: h32(amount), transactionHash: hash }] : [];
    c.txs.set(hash, { block, tx, receipt: { transactionHash: hash, blockNumber: hex(block), blockHash, status, logs } });
    return hash;
  };
  c.rpc = (name) => {
    const f = async (method, [a, b] = []) => {
      const inBlock = (n) => [...c.txs.values()].filter((x) => x.block === n);
      switch (method) {
        case 'eth_chainId': return hex(56);
        case 'eth_call': return hex(6);
        case 'eth_getTransactionReceipt': return c.txs.get(a)?.receipt ?? null;
        case 'eth_getTransactionByHash': return c.txs.get(a)?.tx ?? null;
        case 'eth_getBlockByNumber': {
          const n = a === 'latest' ? c.head : Number(a);
          return { number: hex(n), timestamp: hex(time(n)), hash: h32(1e6 + n), transactions: b ? inBlock(n).map((x) => x.tx) : [] };
        }
        case 'eth_getTransactionCount': {
          if (b !== 'latest' && c.noHistory) throw new Error('no state');
          const n = b === 'latest' ? c.head : Number(b);
          return hex([...c.txs.values()].filter((x) => x.tx.from === a && x.block <= n).length);
        }
        case 'eth_getLogs': {
          if (c.noLogs) throw new Error('limit exceeded');
          return [...c.txs.values()]
            .filter((x) => x.block >= Number(a.fromBlock) && x.block <= Number(a.toBlock))
            .flatMap((x) => x.receipt.logs)
            .filter((l) => l.address === a.address && a.topics.every((tp, i) => l.topics[i] === tp));
        }
        default: throw new Error(method);
      }
    };
    f.host = name;
    return f;
  };
  return c;
}

function setup({ rpcs } = {}) {
  const evm = fakeEvm();
  const clock = { now: evm.time(evm.head) };
  const trades = [];
  const sent = [];
  const used = new Map();
  const rsc = {
    account: async () => ({ balance: (10n ** 18n).toString(), nonce: 0 }),
    query: async (_c, msg) => {
      const [k, v] = Object.entries(msg)[0];
      if (k === 'config') return { verifier: verifierKey.hex };
      if (k === 'assets') return { assets: [...TABLE, { id: 'fake', chain_id: 56, token: PAYEE, decimals: 6, symbol: 'USDT' }] };
      if (k === 'open_trades') return { trades: trades.filter((t) => t.status === 'open') };
      if (k === 'trades_by_account') return { trades: [...trades].reverse() };
      if (k === 'trade') return trades[v.trade_id - 1];
      if (k === 'payment') return { trade_id: used.get(v.tx_hash) ?? null };
      throw new Error(k);
    },
    sendContract: async (_s, payload) => {
      const msg = JSON.parse(payload.subarray(payload.indexOf('{')).toString());
      sent.push(msg);
      const [k, v] = Object.entries(msg)[0];
      const t = trades[v.trade_id - 1];
      t.status = k === 'settle' ? 'released' : 'refunded';
      t.closed_at = clock.now;
      if (k === 'settle') {
        t.tx_hash = v.tx_hash;
        used.set(v.tx_hash, t.id);
      }
      return { success: true };
    },
  };
  const chain = new EvmChain(56, { confirmations: 5, blockSecs: 2, logChunk: 50 }, (rpcs ?? ((e) => [e.rpc('a'), e.rpc('b')]))(evm), 2);
  const v = new Verifier({ rsc, signer: verifierKey, contract: CONTRACT, chains: new Map([[56, chain]]), store: new Store(), table: TABLE, now: () => clock.now, log: () => {} });
  const open = (o = {}) => {
    const t = { id: trades.length + 1, seller: 'aa'.repeat(32), buyer: buyer.hex, asset: 'usdt', chain_id: 56, payer: LINK.wallet, payee: PAYEE, payer_proof: LINK.proof, amount: '1000', fee: '1', pay_amount: '1000', status: 'open', created_at: clock.now, pay_from: clock.now - 30, pay_deadline: clock.now + 600, closed_at: null, tx_hash: null, ...o };
    trades.push(t);
    return t;
  };
  const advance = (secs) => {
    evm.head += secs / 2;
    clock.now += secs;
  };
  return { evm, v, sent, open, advance, clock, trades };
}

test('libera un pago de token solo con confirmaciones', async () => {
  const s = setup();
  const t = s.open();
  await s.v.tick();
  assert.deepEqual(s.v.health().assets, ['usdt', 'bnb']);
  s.advance(10);
  const hash = s.evm.pay();
  s.v.submitHash(t, hash);
  await s.v.tick();
  assert.equal(s.v.status.get(1).state, 'confirming');
  assert.equal(s.v.payBlocker(t), 'in_progress');
  assert.equal(s.sent.length, 0);
  s.advance(10);
  await s.v.tick();
  assert.deepEqual(s.sent, [{ settle: { trade_id: 1, tx_hash: hash } }]);
});

test('encuentra pagos nativos y de token sin hash informado', async () => {
  for (const [asset, token, noLogs] of [['bnb', null, false], ['usdt', TOKEN, false], ['usdt', TOKEN, true]]) {
    const s = setup();
    s.evm.noLogs = noLogs;
    s.open({ asset });
    await s.v.tick();
    s.advance(20);
    s.evm.pay({ to: `0x${'77'.repeat(20)}`, token });
    s.advance(10);
    const hash = s.evm.pay({ token });
    s.advance(60);
    await s.v.tick();
    assert.deepEqual(s.sent, [{ settle: { trade_id: 1, tx_hash: hash } }], asset);
  }
});

test('rechaza pagos inválidos y vence la operación', async () => {
  const s = setup();
  const old = s.evm.pay({ block: 10 });
  const t = s.open();
  await s.v.tick();
  const bad = [old, s.evm.pay({ amount: 999n }), s.evm.pay({ status: '0x0' }), s.evm.pay({ token: `0x${'dd'.repeat(20)}` }), s.evm.pay({ from: `0x${'33'.repeat(20)}` })];
  for (const h of bad) s.v.submitHash(t, h);
  s.advance(20);
  await s.v.tick();
  assert.equal(s.sent.length, 0);
  assert.equal(s.v.status.get(1).state, 'waiting');
  s.advance(700);
  s.evm.pay(); // fuera de plazo
  s.advance(20);
  await s.v.tick();
  assert.deepEqual(s.sent, [{ expire: { trade_id: 1 } }]);
});

test('no vence si no puede revisar la red', async () => {
  const s = setup();
  s.evm.noLogs = true;
  s.evm.noHistory = true;
  s.open();
  await s.v.tick();
  s.advance(800);
  await s.v.tick();
  assert.equal(s.sent.length, 0);
  assert.equal(s.v.status.get(1).state, 'checking');
});

test('no libera si los proveedores discrepan', async () => {
  const s = setup({
    rpcs: (e) => {
      const b = e.rpc('b');
      const liar = async (m, p) => {
        const r = await b(m, p);
        return m === 'eth_getTransactionReceipt' && r ? { ...r, logs: [] } : r;
      };
      return [e.rpc('a'), liar];
    },
  });
  const t = s.open();
  s.v.submitHash(t, s.evm.pay());
  s.advance(800);
  await s.v.tick();
  assert.equal(s.sent.length, 0);
});

test('ignora firmas ajenas y pagos ya usados', async () => {
  const s = setup();
  s.open({ buyer: 'bb'.repeat(32) });
  const hash = s.evm.pay();
  s.advance(20);
  await s.v.tick();
  assert.equal(s.v.status.get(1).state, 'invalid_proof');
  assert.equal(s.sent.length, 0);

  // Liberada a mano por el vendedor: ese pago no sirve para otra cuenta vinculada.
  const other = 'dd'.repeat(32);
  s.open({ buyer: other, payer_proof: link(other).proof, status: 'released', closed_at: s.clock.now });
  const t3 = s.open({ pay_from: s.clock.now - 30 });
  s.v.submitHash(t3, hash);
  await s.v.tick();
  assert.equal(s.sent.length, 0);
});

test('asigna cada pago a la operación del mismo monto', async () => {
  const s = setup();
  const other = 'dd'.repeat(32);
  s.open({ pay_amount: '500' });
  const t2 = s.open({ buyer: other, payer_proof: link(other).proof, pay_amount: '1000' });
  const hash = s.evm.pay({ amount: 1000n });
  s.v.submitHash(t2, hash);
  s.advance(20);
  await s.v.tick();
  await s.v.tick();
  assert.deepEqual(s.sent, [{ settle: { trade_id: 2, tx_hash: hash } }]);
});

test('API: vinculación y permisos de pago', async (ctx) => {
  const s = setup();
  s.open();
  await s.v.tick();
  const server = createServer(s.v);
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  ctx.after(() => server.close());
  const base = `http://127.0.0.1:${server.address().port}/p2p-auto`;
  const call = async (p, body) => {
    const r = await fetch(base + p, body ? { method: 'POST', body: JSON.stringify(body) } : {});
    return { status: r.status, ...(await r.json()) };
  };
  assert.equal((await fetch(`${base}/`)).status, 200);
  assert.equal((await call('/api/health')).ok, true);

  const { id } = await call('/api/sessions', { account: buyer.hex });
  assert.equal((await call(`/api/sessions/${id}`, link('bb'.repeat(32)))).error, 'bad_signature');
  assert.equal((await call(`/api/sessions/${id}`, LINK)).ok, true);
  assert.deepEqual((await call(`/api/sessions/${id}`)).link, LINK);

  const exp = s.clock.now + 600;
  const grant = signGrant(buyer, CONTRACT, 1, exp);
  assert.equal(grantAccount(grant, CONTRACT, 2, s.clock.now), null);
  assert.equal((await call('/api/trades/1/intent', { grant: 'x' })).status, 401);
  assert.equal((await call('/api/trades/1/intent', { grant: signGrant(verifierKey, CONTRACT, 1, exp) })).status, 403);
  const { intent } = await call('/api/trades/1/intent', { grant });
  assert.equal((await call('/api/trades/1/intent', { grant })).error, 'in_progress');
  await call('/api/trades/1/cancel', { grant, intent });
  assert.ok((await call('/api/trades/1/intent', { grant })).intent);
  await call('/api/trades/1/payment', { grant, tx_hash: h32(5) });
  assert.equal((await call('/api/trades/1')).progress.state, 'pending');
});
