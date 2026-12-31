#!/usr/bin/env node
/** Comprueba que los RPC configurados responden y que las monedas tienen los decimales esperados. */
import { ASSETS, CHAINS } from './chains.mjs';
import { hex, httpRpc, TRANSFER_TOPIC } from './evm.mjs';
import { rpcsFor } from './config.mjs';

const pad = (b) => `0x${b.repeat(20).padStart(64, '0')}`;
let bad = false;

async function probe(id, cfg, url) {
  const rpc = httpRpc(url);
  const token = ASSETS.find((a) => a.chain_id === id && a.token).token;
  const res = { host: rpc.host };
  const t = async (name, fn) => {
    try {
      await fn();
      res[name] = 'ok';
    } catch (err) {
      res[name] = err.message.slice(0, 80);
    }
  };
  let head;
  try {
    if (Number(await rpc('eth_chainId')) !== id) throw new Error('chain id distinto');
    head = Number(await rpc('eth_blockNumber'));
  } catch (err) {
    return { host: rpc.host, error: err.message };
  }
  const logs = (from) =>
    rpc('eth_getLogs', [{ address: token, fromBlock: hex(from), toBlock: hex(from + cfg.logChunk - 1), topics: [TRANSFER_TOPIC, pad('12'), pad('34')] }]);
  const hour = Math.ceil(3600 / cfg.blockSecs);
  await t('logs', () => logs(head - cfg.logChunk));
  await t('logs1h', () => logs(head - hour));
  await t('logs24h', () => logs(head - hour * 24));
  await t('nonce1h', () => rpc('eth_getTransactionCount', [`0x${'12'.repeat(20)}`, hex(head - hour)]));
  return res;
}

// `node src/check.mjs 56 https://a https://b` prueba RPC nuevos antes de configurarlos.
const [only, ...custom] = process.argv.slice(2);
for (const [key, cfg] of Object.entries(CHAINS)) {
  const id = Number(key);
  if (only && Number(only) !== id) continue;
  const urls = custom.length ? custom : rpcsFor(id);
  const rows = await Promise.all(urls.map((u) => probe(id, cfg, u)));
  console.log(`\n${cfg.name} (${id})`);
  console.table(rows);
  const up = rows.filter((r) => !r.error).length;
  if (up < 2) {
    bad = true;
    console.log('  Faltan RPC: se necesitan al menos 2.');
  }
  const rpc = httpRpc(urls[Math.max(0, rows.findIndex((r) => !r.error))]);
  for (const a of ASSETS.filter((x) => x.chain_id === id && x.token)) {
    try {
      const d = Number(await rpc('eth_call', [{ to: a.token, data: '0x313ce567' }, 'latest']));
      const s = await rpc('eth_call', [{ to: a.token, data: '0x95d89b41' }, 'latest']);
      const sym = Buffer.from(s.slice(130), 'hex').toString().replace(/\0/g, '');
      if (d !== a.decimals) bad = true;
      console.log(`  ${a.id}: ${sym}, ${d} decimales ${d === a.decimals ? 'ok' : 'NO COINCIDE'}`);
    } catch (err) {
      bad = true;
      console.log(`  ${a.id}: ${err.message}`);
    }
  }
}
process.exitCode = bad ? 1 : 0;
