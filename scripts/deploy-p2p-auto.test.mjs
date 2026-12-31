import assert from 'node:assert/strict';
import http from 'node:http';
import { test } from 'node:test';
import { contractAddress, sha256, signerFromSeed } from '../apps/p2p-verifier/src/rsc.mjs';
import { run } from './deploy-p2p-auto.mjs';
import { deriveAccount, seedFromPhrase } from './deploy-p2p-escrow.mjs';

const PHRASE = 'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about';
const me = deriveAccount(seedFromPhrase(PHRASE)).accountHex;
const verifier = 'ab'.repeat(32);

test('despliega una vez, fondea al verificador y administra', async (ctx) => {
  assert.equal(signerFromSeed(seedFromPhrase(PHRASE)).hex, me);
  const st = { nonce: 0, code: null, contract: null, sent: [], receipts: {} };
  const server = http.createServer(async (req, res) => {
    let b = '';
    for await (const c of req) b += c;
    const { method, params } = JSON.parse(b);
    let result;
    if (method === 'rsc_getNodeInfo') result = { network_id: 'test', chain_id: '3' };
    if (method === 'rsc_getAccount') result = { nonce: st.nonce, balance: (10n ** 20n).toString() };
    if (method === 'rsc_getContractInfo' && st.contract && params.contract === contractAddress(1)) result = { creator: me, label: 'rsc-p2p-auto', code_id: 1 };
    if (method === 'rsc_getCodeInfo' && st.code) result = { checksum: st.code };
    if (method === 'rsc_queryContract') result = st.contract;
    if (method === 'rsc_getContractReceipt') result = st.receipts[params.tx_hash];
    if (method === 'rsc_sendTransaction') {
      const wire = Buffer.from(params.signed_transaction, 'hex');
      const body = wire.subarray(0, wire.length - 96);
      assert.equal(Number(body.readBigUInt64BE(36)), st.nonce++);
      const hash = sha256(Buffer.from('RSC-LEDGER-TX-ID\0'), body).toString('hex');
      const r = { success: true };
      if (body[44] === 2) st.sent.push('fund');
      else {
        const call = body.subarray(49);
        const json = () => JSON.parse(call.subarray(call.indexOf('{')).toString());
        if (call[9] === 1) {
          const { gunzipSync } = await import('node:zlib');
          st.code = sha256(gunzipSync(call.subarray(14))).toString('hex');
          r.code_id = 1;
          st.sent.push('store');
        } else if (call[9] === 2) {
          st.contract = json();
          r.contract = contractAddress(1);
          st.sent.push('init');
        } else st.sent.push(Object.keys(json())[0]);
        st.receipts[hash] = r;
      }
      result = { transaction_hash: hash };
    }
    res.end(JSON.stringify(result ? { result } : { error: { code: -32000, message: 'not found' } }));
  });
  await new Promise((r) => server.listen(0, r));
  ctx.after(() => server.close());
  ctx.mock.method(console, 'log', () => {});
  const base = ['--rpc', `http://127.0.0.1:${server.address().port}/rpc`, '--expect-address', me];
  const io = { promptPhrase: async () => PHRASE, confirm: async () => true, pollMs: 2, waitMs: 3000 };

  await assert.rejects(run([...base, '--verifier', me], io), /distinta/);
  await assert.rejects(run([...base, '--verifier', verifier, '--verifier-url', 'http://x'], io), /https/);
  await assert.rejects(run([...base, '--verifier', verifier], { ...io, confirm: async () => false }), /Cancelado/);
  assert.equal(await run([...base, '--verifier', verifier], io), contractAddress(1));
  assert.equal(st.contract.verifier, verifier);
  await run(base, io);
  await run([...base, '--exec', '{"set_paused":{"paused":true}}'], io);
  await assert.rejects(run([...base, '--exec', '{"settle":{}}'], io), /no admitida/);
  assert.deepEqual(st.sent, ['store', 'fund', 'init', 'set_paused']);
});
