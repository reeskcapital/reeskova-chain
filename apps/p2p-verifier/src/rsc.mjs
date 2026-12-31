/** Cliente de RSC Chain: lecturas, alta de cuenta y transacciones firmadas v2. */
import crypto from 'node:crypto';

const NOT_FOUND = -32000;
const MAX_TX_BYTES = 128 * 1024;
export const GAS_PRICE = 10_000_000n;
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export function uintBe(val, bytes) {
  let rest = BigInt(val);
  if (rest < 0n || rest >= 1n << BigInt(bytes * 8)) throw new Error('entero fuera de rango');
  const out = Buffer.alloc(bytes);
  for (let i = bytes - 1; i >= 0; i -= 1) {
    out[i] = Number(rest & 0xffn);
    rest >>= 8n;
  }
  return out;
}

export function sha256(...parts) {
  const h = crypto.createHash('sha256');
  for (const p of parts) h.update(p);
  return h.digest();
}

const lenPrefixed = (buf) => Buffer.concat([uintBe(buf.length, 4), buf]);
const accountFromKeyId = (keyId) => sha256(Buffer.from('RSC/STATE/ACCOUNT-ID/V1'), keyId);

export function contractAddress(instance) {
  return accountFromKeyId(sha256(Buffer.from('RSC/CONTRACTS/CONTRACT-KEY/V1'), uintBe(instance, 8))).toString('hex');
}

export function parseAccount(text, name = 'cuenta') {
  const clean = String(text ?? '').trim().toLowerCase().replace(/^(0x|rsc)/, '');
  if (!/^[0-9a-f]{64}$/.test(clean)) throw new Error(`${name}: dirección inválida`);
  return clean;
}

export function signerFromSeed(seed) {
  if (seed.length !== 32) throw new Error('clave inválida');
  const privKey = crypto.createPrivateKey({
    key: Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), seed]),
    format: 'der',
    type: 'pkcs8',
  });
  const spki = crypto.createPublicKey(privKey).export({ format: 'der', type: 'spki' });
  const pub = Buffer.from(spki.subarray(spki.length - 32));
  const keyId = sha256(Buffer.from('RSC'), Buffer.from([1, 0, 0]), Buffer.from('KEY-ID'), pub);
  const id = accountFromKeyId(keyId);
  return { privKey, pub, keyId, id, hex: id.toString('hex') };
}

/** Permiso que el comprador firma con su cuenta RSC para informar pagos de una operación. */
export const grantMessage = (contract, tradeId, expires) => `RSC/P2P-AUTO/GRANT/V1|${contract}|${tradeId}|${expires}`;

export function signGrant(signer, contract, tradeId, expires) {
  const sig = crypto.sign(null, Buffer.from(grantMessage(contract, tradeId, expires)), signer.privKey);
  return `${expires}.${signer.pub.toString('hex')}.${sig.toString('hex')}`;
}

/** Cuenta que firmó el permiso, o `null`. */
export function grantAccount(grant, contract, tradeId, now) {
  const m = /^(\d{1,12})\.([0-9a-f]{64})\.([0-9a-f]{128})$/.exec(String(grant ?? ''));
  if (!m || Number(m[1]) < now || Number(m[1]) > now + 2 * 86_400) return null;
  const pub = Buffer.from(m[2], 'hex');
  try {
    const key = crypto.createPublicKey({
      key: Buffer.concat([Buffer.from('302a300506032b6570032100', 'hex'), pub]),
      format: 'der',
      type: 'spki',
    });
    if (!crypto.verify(null, Buffer.from(grantMessage(contract, tradeId, m[1])), key, Buffer.from(m[3], 'hex'))) return null;
  } catch {
    return null;
  }
  return accountFromKeyId(sha256(Buffer.from('RSC'), Buffer.from([1, 0, 0]), Buffer.from('KEY-ID'), pub)).toString('hex');
}

const sign = (signer, body) =>
  crypto.sign(null, Buffer.concat([Buffer.from('RSC'), Buffer.from([1, 0, 1]), body]), signer.privKey);

export function signTx(signer, nonce, payload) {
  const body = Buffer.concat([uintBe(2, 4), signer.id, uintBe(nonce, 8), payload]);
  const wire = Buffer.concat([body, signer.pub, sign(signer, body)]);
  if (wire.length > MAX_TX_BYTES) throw new Error(`La transacción ocupa ${wire.length} bytes y el máximo es ${MAX_TX_BYTES}`);
  return { wire: wire.toString('hex'), hash: sha256(Buffer.from('RSC-LEDGER-TX-ID\0'), body).toString('hex') };
}

/** Alta de cuenta con el mismo formato v1 que usa el nodo. */
export function openingTx(signer) {
  const body = Buffer.concat([uintBe(1, 4), signer.id, uintBe(0, 8), Buffer.from([0x01]), signer.keyId]);
  return { public_key: signer.pub.toString('hex'), signed_transaction: Buffer.concat([body, sign(signer, body)]).toString('hex') };
}

export const transferPayload = (to, amount) =>
  Buffer.concat([Buffer.from([0x02]), Buffer.from(parseAccount(to), 'hex'), uintBe(amount, 16)]);

const header = (gas, kind) => Buffer.concat([Buffer.from([0x01]), uintBe(gas, 8), Buffer.from([kind])]);
const contractPayload = (...parts) => Buffer.concat([Buffer.from([0x04]), lenPrefixed(Buffer.concat(parts))]);
const json = (msg) => lenPrefixed(Buffer.from(JSON.stringify(msg)));

export const storeCodePayload = (gas, wasm) => contractPayload(header(gas, 1), lenPrefixed(wasm));
export function instantiatePayload(gas, codeId, label, msg) {
  const l = Buffer.from(label);
  return contractPayload(header(gas, 2), uintBe(codeId, 8), uintBe(0, 16), uintBe(l.length, 2), l, json(msg));
}
export const executePayload = (gas, contract, msg) =>
  contractPayload(header(gas, 3), Buffer.from(parseAccount(contract), 'hex'), uintBe(0, 16), json(msg));

export class RpcError extends Error {
  constructor(method, code, message, transient = false) {
    super(`${method}: ${message}${code ? ` (${code})` : ''}`);
    this.code = code;
    this.transient = transient;
  }
}

export function makeRsc(url, { pollMs = 2000, waitMs = 90_000, retries = 3 } = {}) {
  async function once(method, params = {}) {
    let res;
    let text;
    try {
      res = await fetch(url, {
        method: 'POST',
        redirect: 'error',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
        signal: AbortSignal.timeout(20_000),
      });
      text = await res.text();
    } catch (err) {
      throw new RpcError(method, 0, `sin conexión (${err.cause?.message || err.message})`, true);
    }
    let body;
    try {
      body = JSON.parse(text);
    } catch {
      throw new RpcError(method, res.status, `respuesta inesperada HTTP ${res.status}`, res.status >= 429);
    }
    if (body.error) {
      if (typeof body.error === 'string') throw new RpcError(method, res.status, body.error, res.status === 429 || res.status >= 500);
      const { code, message } = body.error;
      throw new RpcError(method, code, message, [-32002, -32004, -32005].includes(code));
    }
    return body.result;
  }

  async function read(method, params = {}) {
    for (let i = 1; ; i += 1) {
      try {
        return await once(method, params);
      } catch (err) {
        if (!err.transient || i > retries) throw err;
        await sleep(pollMs * i);
      }
    }
  }

  async function readOrNull(method, params = {}) {
    try {
      return await read(method, params);
    } catch (err) {
      if (err.code === NOT_FOUND) return null;
      throw err;
    }
  }

  const account = (acct) => readOrNull('rsc_getAccount', { account: acct });
  const query = (contract, msg) => read('rsc_queryContract', { contract, msg });

  async function poll(fn, what) {
    const end = Date.now() + waitMs;
    while (Date.now() < end) {
      await sleep(pollMs);
      try {
        const v = await fn();
        if (v) return v;
      } catch (err) {
        if (err.code !== NOT_FOUND && !err.transient) throw err;
      }
    }
    throw new Error(`${what}: no llegó la confirmación a tiempo`);
  }

  async function submit(signer, payload) {
    const acct = await account(signer.hex);
    if (!acct) throw new Error(`La cuenta rsc${signer.hex} no existe en la red`);
    const nonce = Number(acct.nonce);
    const { wire, hash } = signTx(signer, nonce, payload);
    try {
      await once('rsc_sendTransaction', { signed_transaction: wire });
    } catch (err) {
      // Sin respuesta clara: puede haber entrado, así que se espera igual.
      if (!err.transient) throw err;
    }
    return { hash, nonce };
  }

  async function sendContract(signer, payload) {
    const { hash } = await submit(signer, payload);
    const receipt = await poll(() => once('rsc_getContractReceipt', { tx_hash: hash }), hash);
    if (!receipt.success) throw new Error(receipt.error || 'ejecución rechazada');
    return { ...receipt, tx_hash: hash };
  }

  async function transfer(signer, to, amount) {
    const { hash, nonce } = await submit(signer, transferPayload(to, amount));
    await poll(async () => Number((await once('rsc_getAccount', { account: signer.hex })).nonce) > nonce, hash);
    return hash;
  }

  async function ensureAccount(signer) {
    const found = await account(signer.hex);
    if (found) return found;
    await read('rsc_createWallet', openingTx(signer));
    return poll(() => once('rsc_getAccount', { account: signer.hex }), 'alta de cuenta');
  }

  return { read, readOrNull, account, query, sendContract, transfer, ensureAccount };
}
