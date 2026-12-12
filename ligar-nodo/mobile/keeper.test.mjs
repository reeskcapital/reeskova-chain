import assert from 'node:assert/strict'
import test from 'node:test'

import {
  BATCH,
  electKeeper,
  keeperOffset,
  memoryChain,
  MIN_UP_MS,
  QUIET_BASE_SECS,
  SLEEP_BEHIND_MS,
  SLEEP_CAUGHT_UP_MS,
  SLEEP_QUIET_MS,
  stepKeeper,
} from './keeper.mjs'

const SEAT = ['rscaaa', 'rscbbb', 'rscccc', 'rscddd']

function block(height, timestamp, parent = `p${height - 1}`) {
  return {
    hash: `h${height}`,
    height,
    parent_hash: height === 0 ? '0'.repeat(64) : parent,
    timestamp,
    transaction_root: 't',
    transactions: [],
  }
}

function fakeFetch(handlers) {
  return async (_url, init) => {
    const body = JSON.parse(init.body)
    const result = await handlers(body.method, body.params)
    return { ok: true, json: async () => ({ jsonrpc: '2.0', id: 1, result }) }
  }
}

test('el desplazamiento cabe en 0..15 y no cambia', () => {
  const first = keeperOffset('rscc934035665b6a')
  assert.equal(first, keeperOffset('rscc934035665b6a'))
  assert.ok(first >= 0 && first < 16)
})

test('sin cuatro wallets nadie guarda la cadena', () => {
  assert.equal(electKeeper(SEAT.slice(0, 3)), null)
  assert.equal(electKeeper([]), null)
})

test('los cuatro eligen siempre al mismo teléfono', () => {
  const elected = electKeeper(SEAT)
  assert.equal(electKeeper([...SEAT].reverse()), elected)
  assert.ok(SEAT.includes(elected))
})

test('un cuarto que no es el elegido no llama al nodo', async () => {
  const elected = electKeeper(SEAT)
  const other = SEAT.find((address) => address !== elected)
  let calls = 0
  const step = await stepKeeper({
    address: other,
    seat: SEAT,
    startedAtMs: 0,
    nowMs: 10_000,
    store: memoryChain(),
    fetchImpl: async () => {
      calls += 1
      throw new Error('no debía llamar')
    },
  })
  assert.equal(step.role, 'quarter')
  assert.equal(step.synced, 0)
  assert.equal(step.seal, false)
  assert.equal(calls, 0)
  assert.equal(step.sleepMs, SLEEP_CAUGHT_UP_MS)
})

test('el elegido baja un lote corto y duerme si aún falta cadena', async () => {
  const elected = electKeeper(SEAT)
  const now = 1_700_000_000_000
  const fetchImpl = fakeFetch((method, params) => {
    if (method === 'rsc_getNodeInfo') return { latest_height: BATCH + 10 }
    return block(params.height, Math.floor(now / 1000) - 5, params.height === 0 ? '0'.repeat(64) : `h${params.height - 1}`)
  })
  const store = memoryChain()
  const step = await stepKeeper({
    address: elected,
    seat: SEAT,
    startedAtMs: now,
    nowMs: now,
    store,
    fetchImpl,
  })
  assert.equal(step.role, 'keeper')
  assert.equal(step.synced, BATCH)
  assert.equal(step.seal, false)
  assert.equal(step.sleepMs, SLEEP_BEHIND_MS)
  assert.equal((await store.tip()).height, BATCH - 1)
})

test('al día con el droplet no sella y duerme tres minutos', async () => {
  const elected = electKeeper(SEAT)
  const now = 1_700_000_000_000
  const store = memoryChain()
  await store.put(block(0, Math.floor(now / 1000) - 2, '0'.repeat(64)))
  const fetchImpl = fakeFetch((method) => {
    if (method === 'rsc_getNodeInfo') return { latest_height: 0 }
    throw new Error('no hace falta otro bloque')
  })
  const step = await stepKeeper({
    address: elected,
    seat: SEAT,
    startedAtMs: now - MIN_UP_MS,
    nowMs: now,
    store,
    fetchImpl,
  })
  assert.equal(step.synced, 0)
  assert.equal(step.seal, false)
  assert.equal(step.sleepMs, SLEEP_CAUGHT_UP_MS)
})

test('si el droplet no responde y el bloque ya envejeció, sella una vez', async () => {
  const elected = electKeeper(SEAT)
  const now = 1_700_000_000_000
  const store = memoryChain()
  const age = QUIET_BASE_SECS + keeperOffset(elected) + 5
  await store.put(block(3, Math.floor(now / 1000) - age, 'h2'))
  let seals = 0
  const step = await stepKeeper({
    address: elected,
    seat: SEAT,
    startedAtMs: now - MIN_UP_MS - 1000,
    nowMs: now,
    store,
    fetchImpl: async () => {
      throw new Error('caído')
    },
    seal: async (tip) => {
      seals += 1
      assert.equal(tip.height, 3)
    },
  })
  assert.equal(step.seal, true)
  assert.equal(seals, 1)
  assert.equal(step.sleepMs, SLEEP_QUIET_MS)
  assert.equal((await store.tip()).height, 3)
})

test('en el primer minuto no sella aunque el droplet esté caído', async () => {
  const elected = electKeeper(SEAT)
  const now = 1_700_000_000_000
  const store = memoryChain()
  await store.put(block(1, 1, 'h0'))
  const step = await stepKeeper({
    address: elected,
    seat: SEAT,
    startedAtMs: now - 1_000,
    nowMs: now,
    store,
    fetchImpl: async () => {
      throw new Error('caído')
    },
    seal: async () => {
      throw new Error('no debía sellar')
    },
  })
  assert.equal(step.seal, false)
})
