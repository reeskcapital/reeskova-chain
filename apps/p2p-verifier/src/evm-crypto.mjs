/**
 * Keccak-256 y recuperación de firmas EIP-191 (secp256k1), sin dependencias.
 * Solo verifica datos públicos: no maneja claves privadas.
 */

// ---------- Keccak-256 ----------

const MASK = (1n << 64n) - 1n;
const RC = [
  0x0000000000000001n, 0x0000000000008082n, 0x800000000000808an, 0x8000000080008000n,
  0x000000000000808bn, 0x0000000080000001n, 0x8000000080008081n, 0x8000000000008009n,
  0x000000000000008an, 0x0000000000000088n, 0x0000000080008009n, 0x000000008000000an,
  0x000000008000808bn, 0x800000000000008bn, 0x8000000000008089n, 0x8000000000008003n,
  0x8000000000008002n, 0x8000000000000080n, 0x000000000000800an, 0x800000008000000an,
  0x8000000080008081n, 0x8000000000008080n, 0x0000000080000001n, 0x8000000080008008n,
];
const ROT = [0, 1, 62, 28, 27, 36, 44, 6, 55, 20, 3, 10, 43, 25, 39, 41, 45, 15, 21, 8, 18, 2, 61, 56, 14].map(BigInt);
const rotl = (v, n) => (n === 0n ? v : ((v << n) | (v >> (64n - n))) & MASK);

function permute(a) {
  const c = new Array(5);
  const b = new Array(25);
  for (const rc of RC) {
    for (let x = 0; x < 5; x += 1) c[x] = a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20];
    for (let x = 0; x < 5; x += 1) {
      const d = c[(x + 4) % 5] ^ rotl(c[(x + 1) % 5], 1n);
      for (let y = 0; y < 25; y += 5) a[x + y] ^= d;
    }
    for (let x = 0; x < 5; x += 1) {
      for (let y = 0; y < 5; y += 1) b[y + 5 * ((2 * x + 3 * y) % 5)] = rotl(a[x + 5 * y], ROT[x + 5 * y]);
    }
    for (let y = 0; y < 25; y += 5) {
      for (let x = 0; x < 5; x += 1) a[x + y] = b[x + y] ^ (~b[((x + 1) % 5) + y] & MASK & b[((x + 2) % 5) + y]);
    }
    a[0] ^= rc;
  }
}

export function keccak256(input) {
  const data = Buffer.from(input);
  const rate = 136;
  const padded = Buffer.alloc((Math.floor(data.length / rate) + 1) * rate);
  data.copy(padded);
  padded[data.length] ^= 0x01;
  padded[padded.length - 1] ^= 0x80;
  const a = new Array(25).fill(0n);
  for (let off = 0; off < padded.length; off += rate) {
    for (let i = 0; i < rate / 8; i += 1) a[i] ^= padded.readBigUInt64LE(off + i * 8);
    permute(a);
  }
  const out = Buffer.alloc(32);
  for (let i = 0; i < 4; i += 1) out.writeBigUInt64LE(a[i], i * 8);
  return out;
}

// ---------- secp256k1 ----------

const P = 2n ** 256n - 2n ** 32n - 977n;
export const N = 0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;
const G = {
  x: 0x79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798n,
  y: 0x483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8n,
  z: 1n,
};
const INF = { x: 0n, y: 1n, z: 0n };

const mod = (v, m = P) => {
  const r = v % m;
  return r < 0n ? r + m : r;
};

function powMod(base, exp, m) {
  let r = 1n;
  let b = mod(base, m);
  for (let e = exp; e > 0n; e >>= 1n) {
    if (e & 1n) r = (r * b) % m;
    b = (b * b) % m;
  }
  return r;
}

const inv = (v, m = P) => powMod(v, m - 2n, m);

function double(p) {
  if (p.z === 0n || p.y === 0n) return INF;
  const a = (p.x * p.x) % P;
  const b = (p.y * p.y) % P;
  const c = (b * b) % P;
  const d = mod(2n * ((p.x + b) ** 2n - a - c));
  const e = (3n * a) % P;
  const x = mod(e * e - 2n * d);
  return { x, y: mod(e * (d - x) - 8n * c), z: (2n * p.y * p.z) % P };
}

function add(p, q) {
  if (p.z === 0n) return q;
  if (q.z === 0n) return p;
  const z1 = (p.z * p.z) % P;
  const z2 = (q.z * q.z) % P;
  const u1 = (p.x * z2) % P;
  const u2 = (q.x * z1) % P;
  const s1 = (((p.y * z2) % P) * q.z) % P;
  const s2 = (((q.y * z1) % P) * p.z) % P;
  const h = mod(u2 - u1);
  const r = mod(s2 - s1);
  if (h === 0n) return r === 0n ? double(p) : INF;
  const hh = (h * h) % P;
  const hhh = (h * hh) % P;
  const v = (u1 * hh) % P;
  const x = mod(r * r - hhh - 2n * v);
  return { x, y: mod(r * (v - x) - s1 * hhh), z: (((h * p.z) % P) * q.z) % P };
}

function mul(p, k) {
  let r = INF;
  let q = p;
  for (let e = k; e > 0n; e >>= 1n) {
    if (e & 1n) r = add(r, q);
    q = double(q);
  }
  return r;
}

function affine(p) {
  const zi = inv(p.z);
  return { x: (((p.x * zi) % P) * zi) % P, y: ((((p.y * zi) % P) * zi) % P * zi) % P };
}

const toBig = (buf) => BigInt(`0x${buf.toString('hex')}`);
const toBuf = (v) => Buffer.from(v.toString(16).padStart(64, '0'), 'hex');
const addressOf = ({ x, y }) => `0x${keccak256(Buffer.concat([toBuf(x), toBuf(y)])).subarray(12).toString('hex')}`;

export function personalHash(message) {
  const body = Buffer.from(message, 'utf8');
  return keccak256(Buffer.concat([Buffer.from(`\x19Ethereum Signed Message:\n${body.length}`), body]));
}

/** Dirección que firmó `message` con `personal_sign`, o `null` si la firma es inválida. */
export function recoverPersonalSigner(message, signature) {
  return recoverDigestSigner(personalHash(message), signature);
}

export function recoverDigestSigner(digest, signature) {
  if (typeof signature !== 'string' || !/^0x[0-9a-fA-F]{130}$/.test(signature)) return null;
  const sig = Buffer.from(signature.slice(2), 'hex');
  const r = toBig(sig.subarray(0, 32));
  const s = toBig(sig.subarray(32, 64));
  let v = sig[64];
  if (v >= 27) v -= 27;
  if (v > 1 || r === 0n || r >= N || s === 0n || s >= N) return null;
  const alpha = (r ** 3n + 7n) % P;
  let y = powMod(alpha, (P + 1n) / 4n, P);
  if ((y * y) % P !== alpha) return null;
  if (Number(y & 1n) !== v) y = P - y;
  const z = toBig(digest) % N;
  const ri = inv(r, N);
  const q = add(mul({ x: r, y, z: 1n }, (s * ri) % N), mul(G, mod(-z * ri, N)));
  return q.z === 0n ? null : addressOf(affine(q));
}

/** Mensaje que vincula una wallet EVM con una cuenta de RSC Chain. Debe coincidir con el de la app. */
export function linkMessage({ contract, account, wallet }) {
  return [
    'ReeskOva P2P',
    'Link this wallet to your RSC Chain account.',
    'This signature does not move funds.',
    '',
    `Contract: ${contract}`,
    `RSC account: rsc${account}`,
    `Wallet: ${wallet.toLowerCase()}`,
  ].join('\n');
}

export function validLink({ contract, account, wallet, proof }) {
  return recoverPersonalSigner(linkMessage({ contract, account, wallet }), proof) === wallet.toLowerCase();
}

/** Solo para pruebas: firma con una clave de prueba. */
export function signForTest(message, priv, k) {
  const wallet = addressOf(affine(mul(G, priv)));
  const R = affine(mul(G, k));
  const r = R.x % N;
  let s = (inv(k, N) * (toBig(personalHash(message)) + r * priv)) % N;
  let v = Number(R.y & 1n);
  if (s > N / 2n) {
    s = N - s;
    v ^= 1;
  }
  return { wallet, signature: `0x${toBuf(r).toString('hex')}${toBuf(s).toString('hex')}${(27 + v).toString(16)}` };
}
