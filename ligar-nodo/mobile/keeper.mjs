/**
 * Nodo suave del asiento 4/4. La app lo llama una vez y duerme `sleepMs`.
 *
 * Cuatro wallets completan el asiento. Una sola guarda la cadena y puede
 * sellar. Las otras tres no llaman al nodo. No hay bucle ni bloque inventado:
 * `seal` lo conecta después quien ponga aquí el mismo nodo que `rsc-nodo-red`.
 */

export const QUARTERS = 4
export const MIN_UP_MS = 60_000
export const QUIET_BASE_SECS = 12
export const BATCH = 32
export const SLEEP_CAUGHT_UP_MS = 180_000
export const SLEEP_BEHIND_MS = 20_000
export const SLEEP_QUIET_MS = 60_000
export const PUBLIC_RPC = 'http://137.184.37.72/rpc'
const RPC_TIMEOUT_MS = 8_000

/** Mismo desplazamiento que `keeper_offset`: 0 a 15, para no sellar juntos. */
export function keeperOffset(address) {
  let hash = 0
  for (const byte of Buffer.from(String(address))) {
    hash = (mul32(hash, 31) + byte) >>> 0
  }
  return hash % 16
}

function mul32(left, right) {
  const a0 = left & 0xffff
  const a1 = left >>> 16
  const b0 = right & 0xffff
  const b1 = right >>> 16
  return ((a1 * b0 + a0 * b1) * 65536 + a0 * b0) >>> 0
}

function cleanSeat(seat) {
  const seen = new Set()
  const out = []
  for (const raw of seat ?? []) {
    const address = String(raw ?? '').trim().toLowerCase()
    if (!address || seen.has(address)) continue
    seen.add(address)
    out.push(address)
  }
  return out
}

/** La wallet con menor desplazamiento guarda la cadena. Sin 4, nadie. */
export function electKeeper(seat) {
  const addresses = cleanSeat(seat)
  if (addresses.length < QUARTERS) return null
  const four = addresses.slice(0, QUARTERS)
  four.sort((left, right) => {
    const delta = keeperOffset(left) - keeperOffset(right)
    if (delta !== 0) return delta
    return left < right ? -1 : left > right ? 1 : 0
  })
  return four[0]
}

export function quietSeconds(address) {
  return QUIET_BASE_SECS + keeperOffset(address)
}

export function shouldSeal({ upMs, tipTimestamp, nowSec, address }) {
  if (upMs < MIN_UP_MS) return false
  if (typeof tipTimestamp !== 'number' || typeof nowSec !== 'number') return false
  return nowSec - tipTimestamp >= quietSeconds(address)
}

export function memoryChain() {
  const blocks = new Map()
  return {
    async tip() {
      let best = null
      for (const block of blocks.values()) {
        if (!best || block.height > best.height) best = block
      }
      return best ? { height: best.height, timestamp: best.timestamp, hash: best.hash } : null
    },
    async put(block) {
      blocks.set(block.height, block)
    },
    async get(height) {
      return blocks.get(height) ?? null
    },
  }
}

async function rpcCall(url, method, params, fetchImpl, timeoutMs) {
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), timeoutMs)
  try {
    const response = await fetchImpl(url, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
      signal: controller.signal,
    })
    const body = await response.json()
    if (!response.ok || !body || body.error) throw new Error('rpc')
    return body.result
  } finally {
    clearTimeout(timer)
  }
}

function asBlock(value) {
  if (!value || typeof value !== 'object') return null
  const height = value.height
  const timestamp = value.timestamp
  const hash = value.hash
  const parent = value.parent_hash
  if (typeof height !== 'number' || typeof timestamp !== 'number') return null
  if (typeof hash !== 'string' || typeof parent !== 'string') return null
  return {
    hash,
    height,
    parent_hash: parent,
    timestamp,
    transaction_root: typeof value.transaction_root === 'string' ? value.transaction_root : '',
    transactions: Array.isArray(value.transactions) ? value.transactions : [],
  }
}

/**
 * Un paso. Devuelve cuánto dormir.
 * Solo el teléfono elegido baja bloques, y como máximo `BATCH` por despertar.
 */
export async function stepKeeper({
  address,
  seat,
  startedAtMs,
  nowMs = Date.now(),
  store,
  rpcUrl = PUBLIC_RPC,
  fetchImpl = globalThis.fetch,
  seal,
  timeoutMs = RPC_TIMEOUT_MS,
}) {
  const self = String(address ?? '').trim().toLowerCase()
  const keeper = electKeeper(seat)
  const idle = { role: keeper ? 'quarter' : 'waiting', sleepMs: SLEEP_CAUGHT_UP_MS, synced: 0, seal: false, keeper }
  if (!keeper || keeper !== self) return idle

  const upMs = Math.max(0, nowMs - startedAtMs)
  let publicHeight = null
  try {
    const info = await rpcCall(rpcUrl, 'rsc_getNodeInfo', {}, fetchImpl, timeoutMs)
    if (info && typeof info.latest_height === 'number') publicHeight = info.latest_height
  } catch {
    publicHeight = null
  }

  const before = await store.tip()
  let synced = 0
  if (publicHeight !== null) {
    let height = (before?.height ?? -1) + 1
    while (synced < BATCH && height <= publicHeight) {
      let block
      try {
        block = asBlock(await rpcCall(rpcUrl, 'rsc_getBlockByHeight', { height }, fetchImpl, timeoutMs))
      } catch {
        break
      }
      if (!block || block.height !== height) break
      const parent = height === 0 ? null : await store.get(height - 1)
      if (height > 0 && parent && parent.hash !== block.parent_hash) break
      await store.put(block)
      synced += 1
      height += 1
    }
  }

  const tip = await store.tip()
  const caughtUp = publicHeight !== null && tip && tip.height >= publicHeight
  const behind = publicHeight !== null && (!tip || tip.height < publicHeight)
  const quiet = publicHeight === null || caughtUp
  const sealNow = Boolean(
    quiet &&
      tip &&
      shouldSeal({
        upMs,
        tipTimestamp: tip.timestamp,
        nowSec: Math.floor(nowMs / 1000),
        address: self,
      }),
  )
  if (sealNow && typeof seal === 'function') await seal(tip)
  return {
    role: 'keeper',
    sleepMs: behind ? SLEEP_BEHIND_MS : sealNow || publicHeight === null ? SLEEP_QUIET_MS : SLEEP_CAUGHT_UP_MS,
    synced,
    seal: sealNow,
    keeper,
    height: tip?.height ?? null,
  }
}
