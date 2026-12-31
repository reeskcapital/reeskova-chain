import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

/** Clave del verificador. Se crea en el primer arranque y nunca se muestra. */
export function loadOrCreateKey(dir) {
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  const file = path.join(dir, 'verifier.key');
  try {
    fs.writeFileSync(file, crypto.randomBytes(32).toString('hex'), { flag: 'wx', mode: 0o600 });
  } catch (err) {
    if (err.code !== 'EEXIST') throw err;
  }
  const text = fs.readFileSync(file, 'utf8').trim();
  if (!/^[0-9a-f]{64}$/.test(text)) throw new Error(`${file} está dañado`);
  return Buffer.from(text, 'hex');
}

/** Estado auxiliar por operación. Perderlo solo demora la detección. */
export class Store {
  constructor(file = null, contract = '') {
    this.file = file;
    this.contract = contract;
    this.trades = {};
    if (file && fs.existsSync(file)) {
      try {
        const saved = JSON.parse(fs.readFileSync(file, 'utf8'));
        if (saved.contract === contract) this.trades = saved.trades ?? {};
      } catch {
        console.error('state.json ilegible; se empieza de nuevo');
      }
    }
  }

  get(id) {
    return (this.trades[id] ??= { hashes: [], found: [], intent: null, baseline: null, seen: null });
  }

  peek(id) {
    return this.trades[id] ?? null;
  }

  retain(ids) {
    const keep = new Set(ids.map(String));
    let changed = false;
    for (const id of Object.keys(this.trades)) {
      if (!keep.has(id)) {
        delete this.trades[id];
        changed = true;
      }
    }
    if (changed) this.save();
  }

  save() {
    if (!this.file) return;
    const tmp = `${this.file}.tmp`;
    fs.writeFileSync(tmp, JSON.stringify({ contract: this.contract, trades: this.trades }));
    fs.renameSync(tmp, this.file);
  }
}
