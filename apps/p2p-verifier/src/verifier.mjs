import crypto from 'node:crypto';
import { ASSETS, knownAsset } from './chains.mjs';
import { validLink } from './evm-crypto.mjs';
import { executePayload, GAS_PRICE } from './rsc.mjs';

const MAX_HASHES = 8;
const MAX_CANDIDATES = 60;
const SCAN_EVERY = 45;
const RETRY_EXPIRY = 300;
const EXPIRY_MARGIN = 30;
const MAX_HEAD_LAG = 180;
const MIN_GAS_TXS = 20n;
const MAX_EXPIRIES_PER_HOUR = 120;
/** No se permite iniciar un pago con menos tiempo que este. */
export const PAY_CUTOFF = 120;

export const isHash = (h) => typeof h === 'string' && /^0x[0-9a-f]{64}$/.test(h);
const pairOf = (t) => `${t.chain_id}|${t.payer}|${t.payee}`;

export class Verifier {
  constructor({ rsc, signer, contract, chains, store, gas = 1_500_000, table = ASSETS, now, log }) {
    Object.assign(this, { rsc, signer, contract, chains, store, gas, table });
    this.now = now ?? (() => Math.floor(Date.now() / 1000));
    this.log = log ?? ((...a) => console.log(new Date().toISOString(), ...a));
    this.status = new Map();
    this.mem = new Map();
    this.assets = new Map();
    this.chainOk = new Map();
    this.decimalsOk = new Set();
    this.claimed = new Set();
    this.config = null;
    this.ready = false;
    this.problem = 'starting';
    this.lastTick = 0;
    this.expiries = [];
  }

  q(msg) {
    return this.rsc.query(this.contract, msg);
  }

  exec(msg) {
    return this.rsc.sendContract(this.signer, executePayload(this.gas, this.contract, msg));
  }

  health() {
    const fresh = this.now() - this.lastTick < 180;
    const ok = this.ready && fresh;
    const assets = ok
      ? [...this.assets.values()].filter((a) => this.chainOk.get(a.chain_id) && this.usable(a)).map((a) => a.id)
      : [];
    return { ok, problem: ok ? null : this.problem || 'stale', contract: this.contract, verifier: this.signer.hex, assets };
  }

  usable(a) {
    return !a.token || this.decimalsOk.has(a.id);
  }

  async openTrades() {
    const all = [];
    let after = null;
    for (;;) {
      const { trades } = await this.q({ open_trades: { after, limit: 30 } });
      all.push(...trades);
      if (trades.length < 30) return all;
      after = trades[trades.length - 1].id;
    }
  }

  async loadMeta() {
    if (this.config && this.now() - this.metaAt < 60) return;
    const [config, { assets }, acct] = await Promise.all([
      this.q({ config: {} }),
      this.q({ assets: {} }),
      this.rsc.account(this.signer.hex),
    ]);
    this.config = config;
    this.metaAt = this.now();
    this.assets = new Map(assets.map((a) => knownAsset(a, this.table)).filter((a) => a && this.chains.has(a.chain_id)).map((a) => [a.id, a]));
    const need = BigInt(this.gas) * GAS_PRICE * MIN_GAS_TXS;
    if (config.verifier !== this.signer.hex) this.problem = 'wrong_verifier';
    else if (!acct || BigInt(acct.balance) < need) this.problem = 'low_balance';
    else this.problem = null;
    this.ready = !this.problem;
    if (this.problem) this.log(`verificador no disponible: ${this.problem}`);
  }

  async refreshChain(id) {
    const chain = this.chains.get(id);
    try {
      const head = await chain.refresh();
      for (const a of this.assets.values()) {
        if (a.chain_id !== id || this.usable(a)) continue;
        if ((await chain.tokenDecimals(a.token)) === a.decimals) this.decimalsOk.add(a.id);
        else this.log(`${a.id}: decimales distintos en la red`);
      }
      this.chainOk.set(id, this.now() - head.time < MAX_HEAD_LAG);
      return true;
    } catch (err) {
      this.chainOk.set(id, false);
      this.log(err.message);
      return false;
    }
  }

  async tick() {
    await this.loadMeta();
    if (this.problem === 'wrong_verifier') {
      this.lastTick = this.now();
      return;
    }
    const trades = await this.openTrades();
    const active = new Set(trades.map((t) => t.chain_id));
    const idle = this.now() - (this.idleAt ?? 0) >= 120;
    if (idle) this.idleAt = this.now();
    const refreshed = new Set();
    await Promise.all(
      [...this.chains.keys()]
        .filter((id) => active.has(id) || idle)
        .map(async (id) => {
          if (await this.refreshChain(id)) refreshed.add(id);
        }),
    );

    const ids = new Set(trades.map((t) => t.id));
    for (const id of this.mem.keys()) if (!ids.has(id)) this.mem.delete(id);
    for (const id of this.status.keys()) if (!ids.has(id)) this.status.delete(id);
    // Conserva lo anotado para operaciones que se abrieron durante este ciclo.
    const maxId = trades.length ? trades[trades.length - 1].id : 0;
    this.store.retain(
      Object.keys(this.store.trades).filter((id) => ids.has(Number(id)) || (Number(id) > maxId && this.now() - (this.store.peek(id).touched ?? 0) < 300)),
    );

    const older = new Map();
    for (const t of trades) {
      const key = `${pairOf(t)}|${t.asset}`;
      const rivals = older.get(key) ?? [];
      let closed = false;
      try {
        const newer = trades.filter((o) => o.id > t.id && `${pairOf(o)}|${o.asset}` === key && this.memory(o).valid);
        closed = await this.handle(t, refreshed.has(t.chain_id), rivals, newer);
      } catch (err) {
        this.log(`operación ${t.id}: ${err.message}`);
      }
      if (!closed && this.memory(t).valid) older.set(key, [...rivals, t]);
      this.lastTick = this.now();
    }
    this.lastTick = this.now();
  }

  memory(t) {
    let m = this.mem.get(t.id);
    if (!m) {
      m = {
        valid: validLink({ contract: this.contract, account: t.buyer, wallet: t.payer, proof: t.payer_proof }),
        rejected: new Set(),
        free: new Set(),
        scannedAt: 0,
        retryAt: 0,
        cursor: null,
        from: null,
      };
      this.mem.set(t.id, m);
    }
    return m;
  }

  setStatus(id, state, extra = {}) {
    this.status.set(id, { state, ...extra });
  }

  /** Devuelve `true` si la operación quedó cerrada. */
  async handle(t, chainUp, rivals = [], newer = []) {
    const m = this.memory(t);
    m.rivals = rivals;
    m.newer = newer;
    if (!m.valid) {
      this.setStatus(t.id, 'invalid_proof');
      return false;
    }
    const asset = this.assets.get(t.asset);
    if (!asset || asset.chain_id !== t.chain_id) {
      this.setStatus(t.id, 'unsupported');
      return false;
    }
    if (!chainUp || !this.usable(asset)) {
      this.setStatus(t.id, 'unavailable');
      return false;
    }
    const chain = this.chains.get(t.chain_id);
    const rec = this.store.get(t.id);
    const now = this.now();
    if (!rec.seen) {
      rec.seen = now;
      // Solo sirve como referencia si todavía nadie empezó a pagar.
      if (now - t.created_at < 120 && !rec.intent && !rec.hashes.length) {
        rec.baseline = await chain.nonce(t.payer).catch(() => null);
      }
      this.store.save();
    }

    let verdict = await this.evaluate(chain, asset, t, m, rec);
    if (verdict.done) return true;

    m.from ??= await chain.blockAtOrAfter(t.pay_from);
    const expired = now > t.pay_deadline + EXPIRY_MARGIN;

    if (!verdict.hold && expired && now >= m.retryAt) {
      const safe = await chain.block(Math.max(0, chain.head.number - chain.cfg.confirmations));
      if (safe.time > t.pay_deadline) {
        const to = (await chain.blockAtOrAfter(t.pay_deadline + 1)) - 1;
        const scan = await chain.discoverAll(asset, t, m.from, to, rec.intent ? null : rec.baseline);
        this.remember(rec, scan.hashes);
        verdict = await this.evaluate(chain, asset, t, m, rec, true);
        if (verdict.done) return true;
        if (!verdict.hold) {
          if (scan.complete && this.canExpire()) {
            await this.exec({ expire: { trade_id: t.id } });
            this.expiries.push(now);
            this.log(`operación ${t.id}: vencida sin pago`);
            this.setStatus(t.id, 'expired');
            return true;
          }
          m.retryAt = now + RETRY_EXPIRY;
        }
      }
    } else if (!verdict.hold && !expired && now - m.scannedAt >= SCAN_EVERY) {
      m.scannedAt = now;
      const to = chain.head.number;
      const from = m.cursor ?? m.from;
      try {
        this.remember(rec, await chain.discover(asset, t, from, to));
        // Se vuelve a mirar el tramo sin confirmar por si hubo una reorganización.
        m.cursor = Math.max(m.from, to - chain.cfg.confirmations);
        verdict = await this.evaluate(chain, asset, t, m, rec);
        if (verdict.done) return true;
      } catch {
        /* queda el hash informado por la página de pago */
      }
    }
    if (!verdict.hold) this.setStatus(t.id, expired ? 'checking' : 'waiting', rec.rejected ? { rejected: rec.rejected } : {});
    return false;
  }

  canExpire() {
    const now = this.now();
    this.expiries = this.expiries.filter((x) => now - x < 3600);
    return this.expiries.length < MAX_EXPIRIES_PER_HOUR;
  }

  remember(rec, hashes) {
    const add = hashes.filter((h) => isHash(h) && !rec.found.includes(h));
    if (!add.length) return;
    rec.found = [...rec.found, ...add].slice(-MAX_CANDIDATES);
    this.store.save();
  }

  async evaluate(chain, asset, t, m, rec, strict = false) {
    const submitted = new Set(rec.hashes.map((h) => h.hash));
    let hold = false;
    for (const hash of new Set([...submitted, ...rec.found])) {
      if (m.rejected.has(hash)) continue;
      const r = await chain.inspect(hash, asset, t);
      if (r.state === 'invalid') {
        m.rejected.add(hash);
        if (submitted.has(hash)) {
          rec.rejected = { tx_hash: hash, reason: r.reason };
          rec.hashes = rec.hashes.filter((h) => h.hash !== hash);
          if (!rec.hashes.length) rec.intent = null;
          this.store.save();
        }
        continue;
      }
      if (r.state === 'missing') {
        const entry = rec.hashes.find((h) => h.hash === hash);
        if (entry && this.now() - entry.at < 600) {
          hold = true;
          this.setStatus(t.id, 'pending', { tx_hash: hash });
        } else if (entry) {
          rec.hashes = rec.hashes.filter((h) => h.hash !== hash);
          rec.rejected = { tx_hash: hash, reason: 'dropped' };
          if (!rec.hashes.length) rec.intent = null;
          this.store.save();
        } else if (strict) {
          hold = true;
          this.setStatus(t.id, 'checking');
        }
        continue;
      }
      if (r.state === 'pending' || r.state === 'unknown') {
        hold = true;
        this.setStatus(t.id, r.state === 'pending' ? 'pending' : 'checking', { tx_hash: hash });
        continue;
      }
      const claim = `${t.chain_id}|${hash}`;
      if (this.claimed.has(claim) || (!m.free.has(hash) && (await this.taken(t, r)))) {
        m.rejected.add(hash);
        continue;
      }
      m.free.add(hash);
      // Otra cuenta vinculada a la misma wallet tiene una operación con el mismo destino.
      // Gana la del monto exacto; si no, la más antigua.
      const fits = (o) => r.time >= o.pay_from && r.time <= o.pay_deadline && r.amount >= BigInt(o.pay_amount);
      const exact = (o) => r.amount === BigInt(o.pay_amount);
      const rival = [...m.rivals, ...m.newer].find(
        (o) => fits(o) && (o.id < t.id ? exact(o) || !exact(t) : exact(o) && !exact(t)),
      );
      if (rival) {
        this.remember(this.store.get(rival.id), [hash]);
        hold = true;
        this.setStatus(t.id, 'checking', { tx_hash: hash });
        continue;
      }
      if (r.state === 'confirming') {
        hold = true;
        this.setStatus(t.id, 'confirming', { tx_hash: hash, confirmations: r.confirmations, required: r.required });
        continue;
      }
      this.setStatus(t.id, 'settling', { tx_hash: hash });
      try {
        await this.exec({ settle: { trade_id: t.id, tx_hash: hash } });
      } catch (err) {
        m.free.delete(hash);
        this.setStatus(t.id, 'checking', { tx_hash: hash });
        throw err;
      }
      if (this.claimed.size > 5000) this.claimed.clear();
      this.claimed.add(claim);
      this.log(`operación ${t.id}: liberada con ${hash}`);
      this.setStatus(t.id, 'settled', { tx_hash: hash });
      return { done: true };
    }
    return { done: false, hold };
  }

  /** El pago ya se usó, o corresponde a otra operación del mismo par que el vendedor liberó a mano. */
  async taken(t, r) {
    const { trade_id: used } = await this.q({ payment: { chain_id: t.chain_id, tx_hash: r.hash } });
    if (used !== null && used !== undefined) return true;
    let before = null;
    for (let page = 0; page < 5; page += 1) {
      const { trades } = await this.q({ trades_by_account: { account: t.seller, before, limit: 30 } });
      for (const o of trades) {
        if (
          o.id !== t.id &&
          o.status === 'released' &&
          !o.tx_hash &&
          pairOf(o) === pairOf(t) &&
          o.asset === t.asset &&
          r.time >= o.pay_from &&
          r.time <= Math.min(o.pay_deadline, o.closed_at ?? o.pay_deadline) &&
          r.amount >= BigInt(o.pay_amount)
        ) {
          return true;
        }
      }
      const last = trades[trades.length - 1];
      if (trades.length < 30 || last.created_at < t.created_at - 86_400 - 60) return false;
      before = last.id;
    }
    throw new Error('historial del vendedor demasiado largo');
  }

  // ---------- entradas públicas ----------

  submitHash(t, hash) {
    const rec = this.store.get(t.id);
    rec.touched = this.now();
    const m = this.mem.get(t.id);
    if (rec.hashes.some((h) => h.hash === hash) || m?.rejected.has(hash)) return;
    rec.hashes = [...rec.hashes, { hash, at: this.now() }].slice(-MAX_HASHES);
    rec.rejected = null;
    this.store.save();
    if (m) m.retryAt = 0;
  }

  /** Motivo por el que no conviene pagar ahora, o `null`. */
  payBlocker(t) {
    const now = this.now();
    if (t.status !== 'open') return 'closed';
    const rec = this.store.peek(t.id);
    const st = this.status.get(t.id)?.state;
    if (rec?.hashes.length || ['pending', 'confirming', 'settling', 'settled'].includes(st)) return 'in_progress';
    if (now > t.pay_deadline - PAY_CUTOFF) return 'too_late';
    if (st === 'checking') return 'in_progress';
    if (now < t.pay_from) return 'too_early';
    if (!this.health().assets.includes(t.asset)) return 'unavailable';
    if (!this.memory(t).valid) return 'invalid_proof';
    return null;
  }

  /** Reserva el intento de pago para que dos pestañas no paguen lo mismo. */
  beginPayment(t) {
    const blocker = this.payBlocker(t);
    if (blocker) return { error: blocker };
    const rec = this.store.get(t.id);
    const now = this.now();
    if (rec.intent && now - rec.intent.at < 180) return { error: 'in_progress' };
    rec.touched = now;
    rec.intent = { at: now, id: crypto.randomBytes(12).toString('hex') };
    this.store.save();
    return { intent: rec.intent.id };
  }

  /** El usuario rechazó el pago en su wallet. */
  cancelPayment(t, intent) {
    const rec = this.store.peek(t.id);
    if (rec?.intent && rec.intent.id === intent && !rec.hashes.length) {
      rec.intent = null;
      this.store.save();
    }
  }
}
