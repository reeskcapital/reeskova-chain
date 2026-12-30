#!/usr/bin/env node
/**
 * Despliega `rsc-p2p-escrow` (StoreCode + Instantiate) contra un nodo JSON-RPC de `rsc_chain`.
 *
 * Uso:
 *   node scripts/deploy-p2p-escrow.mjs \
 *     --rpc http://127.0.0.1:8545 \
 *     --signing-key <32-o-64-hex-ed25519> \
 *     [--arbiter <64hex>] \
 *     [--treasury <64hex>] \
 *     [--fixed-fee-reesk 0.1] \
 *     [--min-trade-reesk 1] \
 *     [--max-trade-reesk 50000] \
 *     [--payment-window-secs 1800] \
 *     [--dispute-after-secs 900] \
 *     [--wasm contracts/rsc-p2p-escrow/artifacts/rsc_p2p_escrow.wasm]
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';

const AREESK_SCALE = 10n ** 18n;
const TX_VERSION = 1;
const PAYLOAD_CONTRACT = 0x04;
const DOMAIN_TRANSACTION = 1;
const CALL_VERSION_V1 = 0x01;
const KIND_STORE_CODE = 0x01;
const KIND_INSTANTIATE = 0x02;

function argValue(flag, fallback = undefined) {
  const idx = process.argv.indexOf(flag);
  if (idx >= 0 && idx + 1 < process.argv.length) return process.argv[idx + 1];
  return fallback;
}

function parseReeskToAreesk(text) {
  const clean = String(text).trim();
  const match = /^(\d+)(?:\.(\d{1,18}))?$/.exec(clean);
  if (!match) throw new Error(`Monto REESK inválido: ${text}`);
  const whole = BigInt(match[1]);
  const frac = BigInt((match[2] ?? '').padEnd(18, '0'));
  return whole * AREESK_SCALE + frac;
}

function hexToBuf(hex) {
  const clean = hex.trim().toLowerCase().replace(/^0x/, '').replace(/^rsc/, '');
  if (clean.length % 2 !== 0 || !/^[0-9a-f]+$/.test(clean)) {
    throw new Error(`Hex inválido: ${hex}`);
  }
  return Buffer.from(clean, 'hex');
}

function u16be(n) {
  const b = Buffer.alloc(2);
  b.writeUInt16BE(n, 0);
  return b;
}

function u32be(n) {
  const b = Buffer.alloc(4);
  b.writeUInt32BE(n, 0);
  return b;
}

function uintBe(val, bytes) {
  let rest = BigInt(val);
  const out = Buffer.alloc(bytes);
  for (let i = bytes - 1; i >= 0; i -= 1) {
    out[i] = Number(rest & 0xffn);
    rest >>= 8n;
  }
  return out;
}

function domainSha256(domainAscii, ...parts) {
  const h = crypto.createHash('sha256');
  h.update(Buffer.from(domainAscii, 'utf8'));
  for (const p of parts) h.update(p);
  return h.digest();
}

function deriveAccountFromSeed32(seed32) {
  // PKCS#8 DER header for Ed25519 32-byte seed (RFC 8410)
  const pkcs8Prefix = Buffer.from('302e020100300506032b657004220420', 'hex');
  const privKey = crypto.createPrivateKey({
    key: Buffer.concat([pkcs8Prefix, seed32]),
    format: 'der',
    type: 'pkcs8',
  });
  const spki = crypto.createPublicKey(privKey).export({ format: 'der', type: 'spki' });
  const pubKey32 = spki.subarray(spki.length - 32);
  // KeyId = SHA-256("RSC" || version_le=1 || domain=Generic(0) || "KEY-ID" || pubkey[32])
  const keyId = crypto
    .createHash('sha256')
    .update(Buffer.from('RSC', 'utf8'))
    .update(Buffer.from([1, 0, 0]))
    .update(Buffer.from('KEY-ID', 'utf8'))
    .update(pubKey32)
    .digest();
  const accountId = domainSha256('RSC/STATE/ACCOUNT-ID/V1', keyId);
  return { privKey, pubKey32, accountId, accountHex: accountId.toString('hex') };
}

function signContractTx({ privKey, accountId, nonce, callBuf }) {
  const body = Buffer.concat([
    u32be(TX_VERSION),
    accountId,
    uintBe(nonce, 8),
    Buffer.from([PAYLOAD_CONTRACT]),
    u32be(callBuf.length),
    callBuf,
  ]);
  const msg = Buffer.concat([
    Buffer.from('RSC', 'utf8'),
    Buffer.from([1, 0, DOMAIN_TRANSACTION]),
    body,
  ]);
  const sig = crypto.sign(null, msg, privKey);
  return Buffer.concat([body, sig]).toString('hex');
}

async function rpcCall(rpcUrl, method, params = {}) {
  const res = await fetch(rpcUrl, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: Date.now(), method, params }),
  });
  const json = await res.json();
  if (json.error) {
    throw new Error(`RPC ${method} error (${json.error.code}): ${json.error.message}`);
  }
  return json.result;
}

async function waitReceipt(rpcUrl, txHash, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const receipt = await rpcCall(rpcUrl, 'rsc_getContractReceipt', { tx_hash: txHash });
      if (receipt) {
        if (!receipt.success) {
          throw new Error(`Ejecución falló en VM: ${receipt.error || 'unknown'}`);
        }
        return receipt;
      }
    } catch (err) {
      if (!/not found|-32004/i.test(String(err.message))) throw err;
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error(`Timeout esperando recibo de ${txHash}`);
}

async function main() {
  const rpcUrl = argValue('--rpc', process.env.RSC_RPC_URL || 'http://127.0.0.1:8545');
  const keyHex = argValue('--signing-key', process.env.RSC_DEPLOYER_KEY || '');
  if (!keyHex) {
    throw new Error('Falta --signing-key <hex> (o variable RSC_DEPLOYER_KEY)');
  }
  const rawKey = hexToBuf(keyHex);
  const seed32 = rawKey.length === 64 ? rawKey.subarray(0, 32) : rawKey;
  if (seed32.length !== 32) throw new Error('signing-key debe tener 32 o 64 bytes en hex');

  const signer = deriveAccountFromSeed32(seed32);
  const wasmPath = path.resolve(
    argValue('--wasm', 'contracts/rsc-p2p-escrow/artifacts/rsc_p2p_escrow.wasm'),
  );
  if (!fs.existsSync(wasmPath)) {
    throw new Error(`No existe el archivo WASM: ${wasmPath}`);
  }
  const wasmRaw = fs.readFileSync(wasmPath);
  let wasmGz = zlib.gzipSync(wasmRaw, { level: 9 });
  const sidecar = `${wasmPath}.gz`;
  // La cadena admite 128 KiB por transacción. gzip normal de este módulo no entra;
  // el `.wasm.gz` de al lado sí, si descomprime al mismo WASM.
  if (wasmGz.length + 64 > 128 * 1024 && fs.existsSync(sidecar)) {
    const packed = fs.readFileSync(sidecar);
    const unpacked = zlib.gunzipSync(packed);
    if (!unpacked.equals(wasmRaw)) {
      throw new Error(`El gzip ${sidecar} no corresponde a ${wasmPath}`);
    }
    wasmGz = packed;
  }
  if (wasmGz.length + 64 > 128 * 1024) {
    throw new Error(
      `El WASM comprimido ocupa ${wasmGz.length} bytes y no entra en una transacción de 128 KiB`,
    );
  }

  console.log(`RPC:      ${rpcUrl}`);
  console.log(`Deployer: ${signer.accountHex}`);
  console.log(`WASM:     ${wasmRaw.length} bytes (${wasmGz.length} bytes gzip)`);

  const acct = await rpcCall(rpcUrl, 'rsc_getAccount', { account: signer.accountHex });
  let nonce = Number(acct.nonce ?? 0);

  // 1. StoreCode
  const storeCall = Buffer.concat([
    Buffer.from([CALL_VERSION_V1]),
    uintBe(8_000_000n, 8),
    Buffer.from([KIND_STORE_CODE]),
    u32be(wasmGz.length),
    wasmGz,
  ]);
  const storeTxHex = signContractTx({
    privKey: signer.privKey,
    accountId: signer.accountId,
    nonce,
    callBuf: storeCall,
  });
  const storeSub = await rpcCall(rpcUrl, 'rsc_sendTransaction', { signed_transaction: storeTxHex });
  const storeHash = storeSub.transaction_hash || storeSub.tx_hash || storeSub.hash || storeSub;
  console.log(`StoreCode enviado: ${storeHash}`);
  const storeReceipt = await waitReceipt(rpcUrl, storeHash);
  const codeId = Number(storeReceipt.code_id);
  console.log(`code_id=${codeId} (gas_used=${storeReceipt.gas_used})`);
  nonce += 1;

  // 2. Instantiate
  const arbiter = hexToBuf(argValue('--arbiter', signer.accountHex)).toString('hex');
  const treasury = hexToBuf(argValue('--treasury', signer.accountHex)).toString('hex');
  const arbiterEncPubkey = hexToBuf(
    argValue('--arbiter-enc-pubkey', signer.pubKey32.toString('hex')),
  ).toString('hex');
  const fixedFee = parseReeskToAreesk(argValue('--fixed-fee-reesk', '0.1'));
  const minTrade = parseReeskToAreesk(argValue('--min-trade-reesk', '1'));
  const maxTrade = parseReeskToAreesk(argValue('--max-trade-reesk', '50000'));
  const label = argValue('--label', 'rsc-p2p-escrow');

  const initMsg = {
    admin: signer.accountHex,
    arbiter,
    arbiter_enc_pubkey: arbiterEncPubkey,
    treasury,
    fixed_fee: fixedFee.toString(),
    min_trade: minTrade.toString(),
    max_trade: maxTrade.toString(),
    payment_window_secs: Number(argValue('--payment-window-secs', '1800')),
    dispute_after_secs: Number(argValue('--dispute-after-secs', '900')),
    max_open_trades_per_buyer: Number(argValue('--max-open-trades', '3')),
    max_open_ads_per_account: Number(argValue('--max-open-ads', '5')),
  };
  const labelBuf = Buffer.from(label, 'utf8');
  const msgBuf = Buffer.from(JSON.stringify(initMsg), 'utf8');
  const initCall = Buffer.concat([
    Buffer.from([CALL_VERSION_V1]),
    uintBe(2_000_000n, 8),
    Buffer.from([KIND_INSTANTIATE]),
    uintBe(BigInt(codeId), 8),
    uintBe(0n, 16),
    u16be(labelBuf.length),
    labelBuf,
    u32be(msgBuf.length),
    msgBuf,
  ]);
  const initTxHex = signContractTx({
    privKey: signer.privKey,
    accountId: signer.accountId,
    nonce,
    callBuf: initCall,
  });
  const initSub = await rpcCall(rpcUrl, 'rsc_sendTransaction', { signed_transaction: initTxHex });
  const initHash = initSub.transaction_hash || initSub.tx_hash || initSub.hash || initSub;
  console.log(`Instantiate enviado: ${initHash}`);
  const initReceipt = await waitReceipt(rpcUrl, initHash);
  console.log(`Contrato P2P desplegado en: ${initReceipt.contract} (gas_used=${initReceipt.gas_used})`);
}

main().catch((err) => {
  console.error(err.message || err);
  process.exit(1);
});
