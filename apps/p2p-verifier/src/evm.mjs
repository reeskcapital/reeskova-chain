/** Lectura de pagos en redes EVM con acuerdo entre varios proveedores RPC. */

export const TRANSFER_TOPIC = '0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef';
const MAX_NATIVE_TXS = 40;
const MAX_LINEAR_SCAN = 150;
const MAX_LOG_CALLS = 80;

export const hex = (n) => `0x${BigInt(n).toString(16)}`;
const low = (v) => (typeof v === 'string' ? v.toLowerCase() : '');
const topicAddr = (a) => `0x${a.slice(2).padStart(64, '0')}`;

function num(v) {
  if (typeof v !== 'string' || !/^0x[0-9a-fA-F]+$/.test(v)) throw new Error('número RPC inválido');
  const n = Number(BigInt(v));
  if (!Number.isSafeInteger(n)) throw new Error('número RPC fuera de rango');
  return n;
}

function big(v) {
  if (typeof v !== 'string' || !/^0x[0-9a-fA-F]+$/.test(v)) throw new Error('monto RPC inválido');
  return BigInt(v);
}

export function httpRpc(url, timeoutMs = 12_000) {
  const host = new URL(url).host; // La ruta puede llevar una clave de API: no se registra.
  const call = async (method, params = []) => {
    let body;
    try {
      const res = await fetch(url, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
        signal: AbortSignal.timeout(timeoutMs),
      });
      body = await res.json();
    } catch (err) {
      throw new Error(`${host} ${method}: ${err.name === 'TimeoutError' ? 'sin respuesta' : 'falló'}`);
    }
    if (body.error) throw new Error(`${host} ${method}: ${String(body.error.message).slice(0, 120)}`);
    if (!('result' in body)) throw new Error(`${host} ${method}: respuesta inválida`);
    return body.result;
  };
  call.host = host;
  return call;
}

/** Monto que una transacción movió de `payer` a `payee`. */
export function paidAmount(asset, trade, tx, receipt) {
  if (low(receipt.status) !== '0x1') return 0n;
  if (!asset.token) {
    return low(tx.from) === trade.payer && low(tx.to) === trade.payee ? big(tx.value) : 0n;
  }
  let total = 0n;
  for (const log of receipt.logs ?? []) {
    const t = (log.topics ?? []).map(low);
    if (
      low(log.address) === asset.token &&
      !log.removed &&
      t.length === 3 &&
      t[0] === TRANSFER_TOPIC &&
      t[1] === topicAddr(trade.payer) &&
      t[2] === topicAddr(trade.payee) &&
      /^0x[0-9a-fA-F]{64}$/.test(log.data ?? '')
    ) {
      total += BigInt(log.data);
    }
  }
  return total;
}

export class EvmChain {
  constructor(chainId, cfg, rpcs, quorum = 2) {
    if (rpcs.length < quorum) throw new Error(`La red ${chainId} necesita al menos ${quorum} RPC`);
    this.id = Number(chainId);
    this.cfg = cfg;
    this.rpcs = rpcs;
    this.quorum = quorum;
    this.checked = new Set();
    this.heads = new Map();
    this.blocks = new Map();
    this.chunks = new Map();
  }

  async ensureChain(rpc) {
    if (this.checked.has(rpc)) return;
    if (num(await rpc('eth_chainId')) !== this.id) throw new Error(`${rpc.host}: chain id distinto de ${this.id}`);
    this.checked.add(rpc);
  }

  /** Actualiza la altura de cada proveedor. Falla si no responden suficientes. */
  async refresh() {
    const heads = new Map();
    await Promise.all(
      this.rpcs.map(async (rpc) => {
        try {
          await this.ensureChain(rpc);
          const b = await rpc('eth_getBlockByNumber', ['latest', false]);
          heads.set(rpc, { number: num(b.number), time: num(b.timestamp) });
        } catch {
          /* proveedor caído */
        }
      }),
    );
    // Conserva el orden configurado.
    this.heads = new Map(this.rpcs.filter((r) => heads.has(r)).map((r) => [r, heads.get(r)]));
    if (this.heads.size < this.quorum) throw new Error(`red ${this.id}: solo ${this.heads.size} RPC disponibles`);
    const sorted = [...this.heads.values()].sort((a, b) => b.number - a.number);
    this.head = sorted[this.quorum - 1];
    return this.head;
  }

  get live() {
    return [...this.heads.keys()];
  }

  /** Primer proveedor que responde. */
  async any(fn) {
    let last = new Error(`red ${this.id}: sin RPC`);
    for (const rpc of this.live) {
      try {
        return await fn(rpc);
      } catch (err) {
        last = err;
      }
    }
    throw last;
  }

  async block(n, rpc) {
    const hit = this.blocks.get(n);
    if (hit) return hit;
    const get = async (r) => {
      const b = await r('eth_getBlockByNumber', [hex(n), false]);
      if (!b) throw new Error('bloque no encontrado');
      return { number: num(b.number), time: num(b.timestamp), hash: low(b.hash) };
    };
    const b = rpc ? await get(rpc) : await this.any(get);
    if (n <= this.head.number - this.cfg.confirmations) {
      if (this.blocks.size > 5000) this.blocks.clear();
      this.blocks.set(n, b);
    }
    return b;
  }

  /** Primer bloque con hora >= `time` (o `head + 1` si todavía no existe). */
  async blockAtOrAfter(time) {
    const head = this.head;
    if (head.time < time) return head.number + 1;
    let span = Math.ceil((head.time - time) / this.cfg.blockSecs) + 20;
    let lo = Math.max(0, head.number - span);
    while (lo > 0 && (await this.block(lo)).time >= time) {
      span *= 2;
      lo = Math.max(0, head.number - span);
    }
    if (lo === 0 && (await this.block(0)).time >= time) return 0;
    let hi = head.number;
    while (hi - lo > 1) {
      const mid = Math.floor((lo + hi) / 2);
      if ((await this.block(mid)).time >= time) hi = mid;
      else lo = mid;
    }
    return hi;
  }

  async view(rpc, hash, asset, trade) {
    const receipt = await rpc('eth_getTransactionReceipt', [hash]);
    if (!receipt) {
      const tx = await rpc('eth_getTransactionByHash', [hash]);
      return { state: tx ? 'pending' : 'missing', from: low(tx?.from) };
    }
    if (low(receipt.transactionHash) !== hash) throw new Error('recibo de otra transacción');
    const blockNumber = num(receipt.blockNumber);
    const [tx, b] = await Promise.all([
      asset.token ? null : rpc('eth_getTransactionByHash', [hash]),
      rpc('eth_getBlockByNumber', [hex(blockNumber), false]),
    ]);
    if (!b || (!asset.token && !tx)) throw new Error('datos incompletos');
    if (low(b.hash) !== low(receipt.blockHash)) throw new Error('recibo fuera de la cadena');
    if (tx && (low(tx.hash) !== hash || low(tx.blockHash) !== low(receipt.blockHash))) throw new Error('transacción inconsistente');
    return {
      state: 'mined',
      blockNumber,
      blockHash: low(receipt.blockHash),
      time: num(b.timestamp),
      amount: paidAmount(asset, trade, tx, receipt),
      confirmations: this.heads.get(rpc).number - blockNumber + 1,
    };
  }

  /**
   * Evalúa un pago. Estados:
   * confirmed | confirming | pending | missing | invalid | unknown
   * `unknown` significa que no hay certeza: no se liquida ni se vence.
   */
  async inspect(hash, asset, trade) {
    const results = await Promise.allSettled(this.live.map((rpc) => this.view(rpc, hash, asset, trade)));
    const views = results.filter((r) => r.status === 'fulfilled').map((r) => r.value);
    const mined = views.filter((v) => v.state === 'mined');
    if (mined.length === 0) {
      if (views.some((v) => v.state === 'pending' && v.from === trade.payer)) return { state: 'pending' };
      return views.length >= this.quorum ? { state: 'missing' } : { state: 'unknown' };
    }
    const v = mined[0];
    const agree = mined.every((m) => m.blockHash === v.blockHash && m.time === v.time && m.amount === v.amount);
    if (!agree || mined.length < this.quorum) return { state: 'unknown' };
    const info = { hash, amount: v.amount, time: v.time, blockNumber: v.blockNumber, required: this.cfg.confirmations };
    if (v.amount < BigInt(trade.pay_amount)) return { ...info, state: 'invalid', reason: 'amount' };
    if (v.time < trade.pay_from || v.time > trade.pay_deadline) return { ...info, state: 'invalid', reason: 'time' };
    const deep = mined.filter((m) => m.confirmations >= this.cfg.confirmations).length;
    const confirmations = Math.max(0, Math.min(...mined.map((m) => m.confirmations)));
    return { ...info, confirmations, state: deep >= this.quorum ? 'confirmed' : 'confirming' };
  }

  async nonce(addr, rpc) {
    const get = async (r) => num(await r('eth_getTransactionCount', [addr, 'latest']));
    return rpc ? get(rpc) : this.any(get);
  }

  /** Revisión completa de [from, to] en un proveedor. */
  async scan(rpc, asset, trade, from, to) {
    if (!asset.token) return this.scanByNonce(rpc, asset, trade, from, to);
    try {
      return await this.scanLogs(rpc, asset, trade, from, to);
    } catch (err) {
      // Muchos RPC públicos limitan eth_getLogs: se revisan los envíos del pagador.
      return this.scanByNonce(rpc, asset, trade, from, to).catch(() => {
        throw err;
      });
    }
  }

  /** Búsqueda rápida de hashes candidatos. */
  async discover(asset, trade, from, to) {
    if (to < from) return [];
    return this.any((rpc) => this.scan(rpc, asset, trade, from, Math.min(to, this.heads.get(rpc).number)));
  }

  /**
   * Revisión previa a dar un pago por inexistente.
   * `witnesses` cuenta los proveedores que revisaron todo el rango. Un proveedor
   * que no puede revisar cuenta solo si `baseline` (nonce anotado al abrir la
   * operación) sigue igual, es decir, si el pagador no envió nada.
   */
  async discoverAll(asset, trade, from, to, baseline = null) {
    const found = new Set();
    let full = 0;
    let witnesses = 0;
    for (const rpc of this.live) {
      if (witnesses >= this.quorum && full > 0) break;
      if (this.heads.get(rpc).number < to) continue;
      try {
        for (const h of await this.scan(rpc, asset, trade, from, to)) found.add(h);
        full += 1;
        witnesses += 1;
      } catch {
        if (baseline !== null && (await this.nonce(trade.payer, rpc).catch(() => null)) === baseline) witnesses += 1;
      }
    }
    return { hashes: [...found], complete: full > 0 && witnesses >= this.quorum };
  }

  async scanLogs(rpc, asset, trade, from, to) {
    const out = [];
    let chunk = this.chunks.get(rpc) ?? this.cfg.logChunk;
    let calls = 0;
    for (let start = from; start <= to; ) {
      calls += 1;
      if (calls > MAX_LOG_CALLS) throw new Error('rango demasiado largo para eth_getLogs');
      const end = Math.min(to, start + chunk - 1);
      let logs;
      try {
        logs = await rpc('eth_getLogs', [
          { address: asset.token, fromBlock: hex(start), toBlock: hex(end), topics: [TRANSFER_TOPIC, topicAddr(trade.payer), topicAddr(trade.payee)] },
        ]);
      } catch (err) {
        if (chunk <= 50) throw err;
        chunk = Math.max(50, Math.floor(chunk / 5));
        continue;
      }
      if (!Array.isArray(logs)) throw new Error('logs inválidos');
      this.chunks.set(rpc, chunk);
      for (const l of logs) out.push(low(l.transactionHash));
      start = end + 1;
    }
    return [...new Set(out)];
  }

  async sentIn(rpc, asset, trade, n) {
    const b = await rpc('eth_getBlockByNumber', [hex(n), true]);
    if (!b || !Array.isArray(b.transactions)) throw new Error('bloque no encontrado');
    return b.transactions
      .filter((t) => low(t.from) === trade.payer && (asset.token || low(t.to) === trade.payee))
      .map((t) => low(t.hash));
  }

  /** Busca por nonce del pagador: solo abre los bloques donde ese nonce subió. */
  async scanByNonce(rpc, asset, trade, from, to) {
    const nonceAt = async (n) => num(await rpc('eth_getTransactionCount', [trade.payer, hex(n)]));
    let n0;
    let n1;
    try {
      [n0, n1] = await Promise.all([nonceAt(Math.max(0, from - 1)), nonceAt(to)]);
    } catch (err) {
      if (asset.token || to - from + 1 > MAX_LINEAR_SCAN) throw err;
      const out = [];
      for (let n = from; n <= to; n += 1) out.push(...(await this.sentIn(rpc, asset, trade, n)));
      return out;
    }
    if (n1 - n0 > MAX_NATIVE_TXS || n1 < n0) throw new Error('demasiados movimientos del pagador');
    const blocks = [];
    const walk = async (lo, hi, a, b) => {
      // `a` es el nonce tras el bloque `lo`; `b` tras `hi`.
      if (a === b) return;
      if (hi - lo === 1) {
        blocks.push(hi);
        return;
      }
      const mid = Math.floor((lo + hi) / 2);
      const m = await nonceAt(mid);
      await walk(lo, mid, a, m);
      await walk(mid, hi, m, b);
    };
    await walk(from - 1, to, n0, n1);
    const out = [];
    for (const n of blocks) out.push(...(await this.sentIn(rpc, asset, trade, n)));
    return out;
  }

  async tokenDecimals(token) {
    return this.any(async (rpc) => num(await rpc('eth_call', [{ to: token, data: '0x313ce567' }, 'latest'])));
  }
}
