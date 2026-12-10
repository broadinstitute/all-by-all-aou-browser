import assert from 'node:assert/strict'
import test from 'node:test'

import {
  classifyFullPhewasError,
  FullPhewasCache,
  fullPhewasRequestKey,
  fullPhewasRetryDelayMs,
  isRetryableFullPhewasError,
  unwrapFullPhewasResponse,
} from './VariantPage/fullVariantPhewasCache'

const envelope = (rows: unknown[]) => ({
  data: rows,
  count: rows.length,
  storage_source: 'hail_mt',
  time: 0.4,
  total_tested: 3555,
})

const httpError = (status: number, headers: Record<string, string> = {}) =>
  Object.assign(new Error(`HTTP ${status}`), { response: { status, headers } })

const noSleep = async () => {}

test('request key covers variant, ancestry and sequencing type', () => {
  assert.equal(fullPhewasRequestKey('1-2-A-C', 'meta', 'exomes'), '1-2-A-C|meta|exomes')
  assert.notEqual(
    fullPhewasRequestKey('1-2-A-C', 'meta', 'exomes'),
    fullPhewasRequestKey('1-2-A-C', 'meta', 'genomes')
  )
})

test('LookupResult envelope is unwrapped; malformed bodies are rejected', () => {
  const payload = unwrapFullPhewasResponse(envelope([{ phenotype: 'A', pvalue: 0.1 }]))
  assert.equal(payload.rows.length, 1)
  assert.equal(payload.count, 1)
  assert.equal(payload.totalTested, 3555)
  assert.equal(payload.storageSource, 'hail_mt')
  assert.deepEqual(unwrapFullPhewasResponse([]).rows, [])
  assert.throws(() => unwrapFullPhewasResponse({ nope: true }), /Malformed/)
})

test('concurrent loads share one in-flight request', async () => {
  let calls = 0
  const cache = new FullPhewasCache(async () => {
    calls += 1
    return envelope([{ phenotype: 'A', pvalue: 0.1 }])
  }, 8, noSleep)
  const [a, b] = await Promise.all([cache.load('k', '/u'), cache.load('k', '/u')])
  assert.equal(calls, 1)
  assert.equal(a, b)
  assert.equal(cache.peek('k')?.status, 'success')
  await cache.load('k', '/u')
  assert.equal(calls, 1)
})

const flush = () => new Promise<void>((resolve) => setImmediate(resolve))

test('a failure is shared as an error entry and the next load refetches', async () => {
  let calls = 0
  const cache = new FullPhewasCache(async () => {
    calls += 1
    if (calls === 1) throw httpError(400)
    return envelope([])
  }, 8, noSleep)
  await assert.rejects(cache.load('k', '/u'))
  await flush()
  assert.equal(cache.peek('k')?.status, 'error')
  const ok = await cache.load('k', '/u')
  assert.equal(ok.rows.length, 0)
  assert.equal(calls, 2)
})

test('one automatic retry for transient errors, none for 4xx or client timeouts', async () => {
  let calls = 0
  const flaky = new FullPhewasCache(async () => {
    calls += 1
    if (calls === 1) throw httpError(503, { 'retry-after': '1' })
    return envelope([{ phenotype: 'A', pvalue: 0.5 }])
  }, 8, noSleep)
  assert.equal((await flaky.load('k', '/u')).rows.length, 1)
  assert.equal(calls, 2)

  let failing = 0
  const alwaysDown = new FullPhewasCache(async () => {
    failing += 1
    throw httpError(500)
  }, 8, noSleep)
  await assert.rejects(alwaysDown.load('k', '/u'))
  assert.equal(failing, 2)

  assert.equal(isRetryableFullPhewasError(httpError(400)), false)
  assert.equal(isRetryableFullPhewasError(httpError(504)), true)
  assert.equal(isRetryableFullPhewasError(Object.assign(new Error('t'), { code: 'ECONNABORTED' })), false)
  assert.equal(isRetryableFullPhewasError(new Error('Network Error')), true)
  assert.equal(fullPhewasRetryDelayMs(httpError(503, { 'retry-after': '30' })), 3000)
  assert.equal(fullPhewasRetryDelayMs(httpError(503)), 1000)
})

test('timeouts are classified for the timeout note', () => {
  assert.equal(classifyFullPhewasError(Object.assign(new Error('timeout'), { code: 'ECONNABORTED' })).isTimeout, true)
  assert.equal(classifyFullPhewasError(httpError(504)).isTimeout, true)
  const e = classifyFullPhewasError(httpError(503))
  assert.equal(e.isTimeout, false)
  assert.equal(e.status, 503)
})

test('LRU evicts the least recently used entry beyond the cap', async () => {
  const cache = new FullPhewasCache(async () => envelope([]), 2, noSleep)
  await cache.load('a', '/a')
  await cache.load('b', '/b')
  cache.peek('a')
  await cache.load('c', '/c')
  assert.deepEqual(cache.keys().sort(), ['a', 'c'])
  assert.equal(cache.size, 2)
})

test('subscribers on one key share loading, error and retry state', async () => {
  let calls = 0
  const cache = new FullPhewasCache(async () => {
    calls += 1
    if (calls === 1) throw httpError(400)
    return envelope([{ phenotype: 'A', pvalue: 0.1 }])
  }, 8, noSleep)
  const seenA: string[] = []
  const seenB: string[] = []
  const unsubA = cache.subscribe('k', () => seenA.push(cache.peek('k')?.status ?? 'none'))
  const unsubB = cache.subscribe('k', () => seenB.push(cache.peek('k')?.status ?? 'none'))

  // instance A starts the request; B joins it (no second fetch)
  cache.ensure('k', '/u')
  cache.ensure('k', '/u')
  await flush()
  assert.equal(calls, 1)
  assert.deepEqual(seenA, ['loading', 'error'])
  assert.deepEqual(seenB, ['loading', 'error'])

  // a retry from instance B updates A as well
  cache.retry('k', '/u')
  cache.retry('k', '/u') // no-op while in flight
  await flush()
  assert.equal(calls, 2)
  assert.deepEqual(seenA, ['loading', 'error', 'loading', 'success'])
  assert.deepEqual(seenB, seenA)

  unsubA()
  unsubB()
  cache.retry('k', '/u')
  await flush()
  assert.equal(seenA.length, 4)
})

test('a stale request result never overwrites a newer retry', async () => {
  const resolvers: Array<(v: unknown) => void> = []
  const cache = new FullPhewasCache(
    () => new Promise((resolve) => resolvers.push(resolve)),
    8,
    noSleep
  )
  cache.ensure('k', '/u')
  cache.invalidate('k')
  cache.ensure('k', '/u')
  resolvers[1](envelope([{ phenotype: 'NEW', pvalue: 0.1 }]))
  await flush()
  resolvers[0](envelope([{ phenotype: 'OLD', pvalue: 0.1 }]))
  await flush()
  const entry = cache.peek('k')
  assert.equal(entry?.status, 'success')
  assert.equal(entry?.status === 'success' && (entry.data.rows[0] as any).phenotype, 'NEW')
})

test('LRU eviction skips entries that still have subscribers', async () => {
  const cache = new FullPhewasCache(async () => envelope([]), 1, noSleep)
  const unsub = cache.subscribe('a', () => {})
  await cache.load('a', '/a')
  await cache.load('b', '/b')
  assert.equal(cache.has('a'), true)
  assert.equal(cache.has('b'), true) // newest kept; cap briefly exceeded
  unsub()
  await cache.load('c', '/c')
  assert.equal(cache.has('a'), false)
})
