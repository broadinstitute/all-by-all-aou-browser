/**
 * In-memory, in-flight-deduplicating cache for full variant PheWAS responses.
 *
 * Dependency-free (no React/axios/window) so node:test can exercise it; the
 * React hook in useFullVariantPhewas.ts injects the real fetcher.
 * Deliberately not persisted (no PouchDB): responses are ~3,500 rows.
 */

export interface FullPhewasPayload<R> {
  rows: R[]
  count: number
  totalTested: number | null
  storageSource: string | null
  warnings: string[]
}

export interface FullPhewasError {
  message: string
  status: number | null
  isTimeout: boolean
}

/**
 * One immutable snapshot per state change (new object each time), so subscribers
 * can compare by identity. The cache entry is the single source of truth shared
 * by every hook instance on the same key.
 */
export type FullPhewasEntry<R> =
  | { status: 'loading'; promise: Promise<FullPhewasPayload<R>> }
  | { status: 'success'; promise: Promise<FullPhewasPayload<R>>; data: FullPhewasPayload<R> }
  | { status: 'error'; promise: Promise<FullPhewasPayload<R>>; error: unknown }

export type FullPhewasListener = () => void

/** Raw response body, plus optional response headers, as returned by the fetcher. */
export type FullPhewasFetcher = (url: string) => Promise<unknown>

export const FULL_PHEWAS_CACHE_MAX_ENTRIES = 8

export const fullPhewasRequestKey = (
  variantId: string,
  ancestryGroup: string,
  sequencingType: string
): string => `${variantId}|${ancestryGroup}|${sequencingType}`

/** Unwrap a LookupResult envelope (`{data, count, ...}`) or accept a bare array. */
export function unwrapFullPhewasResponse<R>(body: unknown): FullPhewasPayload<R> {
  if (Array.isArray(body)) {
    return { rows: body as R[], count: body.length, totalTested: null, storageSource: null, warnings: [] }
  }
  const envelope = (body ?? {}) as Record<string, unknown>
  if (!Array.isArray(envelope.data)) {
    throw Object.assign(new Error('Malformed full PheWAS response'), { code: 'EMALFORMED' })
  }
  const rows = envelope.data as R[]
  return {
    rows,
    count: typeof envelope.count === 'number' ? envelope.count : rows.length,
    totalTested: typeof envelope.total_tested === 'number' ? envelope.total_tested : null,
    storageSource: typeof envelope.storage_source === 'string' ? envelope.storage_source : null,
    warnings: Array.isArray(envelope.warnings) ? (envelope.warnings as string[]) : [],
  }
}

interface ErrorLike {
  message?: string
  code?: string
  status?: number | null
  response?: { status?: number; headers?: Record<string, string | undefined> }
}

/** Normalize axios-style errors. Client timeout (ECONNABORTED/ETIMEDOUT) and HTTP 504 are timeouts. */
export function classifyFullPhewasError(err: unknown): FullPhewasError {
  const e = (err ?? {}) as ErrorLike
  const status = e.response?.status ?? (typeof e.status === 'number' ? e.status : null)
  const isTimeout = e.code === 'ECONNABORTED' || e.code === 'ETIMEDOUT' || status === 504
  return { message: e.message || 'Request failed', status, isTimeout }
}

/**
 * One automatic retry for transient failures: no response (network), 500, 502, 503, 504.
 * A client-side timeout is not retried automatically (it would double a 30 s wait);
 * the user can press Retry. 4xx is never retried.
 */
export function isRetryableFullPhewasError(err: unknown): boolean {
  const e = (err ?? {}) as ErrorLike
  if (e.code === 'ECONNABORTED' || e.code === 'ETIMEDOUT') return false
  if (e.code === 'ERR_CANCELED' || e.code === 'EMALFORMED') return false
  const status = e.response?.status
  if (status === undefined) return true
  return status === 500 || status === 502 || status === 503 || status === 504
}

/** Delay before the retry: honour a small Retry-After (seconds), capped at 3 s; default 1 s. */
export function fullPhewasRetryDelayMs(err: unknown): number {
  const header = (err as ErrorLike)?.response?.headers?.['retry-after']
  const seconds = header !== undefined ? Number(header) : NaN
  if (Number.isFinite(seconds) && seconds >= 0) return Math.min(seconds, 3) * 1000
  return 1000
}

const defaultSleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms))

export class FullPhewasCache<R> {
  private readonly entries = new Map<string, FullPhewasEntry<R>>()
  private readonly listeners = new Map<string, Set<FullPhewasListener>>()

  constructor(
    private readonly fetcher: FullPhewasFetcher,
    private readonly maxEntries: number = FULL_PHEWAS_CACHE_MAX_ENTRIES,
    private readonly sleep: (ms: number) => Promise<void> = defaultSleep
  ) {}

  /** Look up without starting a request; refreshes LRU position. */
  peek(key: string): FullPhewasEntry<R> | undefined {
    const entry = this.entries.get(key)
    if (entry) {
      this.entries.delete(key)
      this.entries.set(key, entry)
    }
    return entry
  }

  has(key: string): boolean {
    return this.entries.has(key)
  }

  keys(): string[] {
    return Array.from(this.entries.keys())
  }

  get size(): number {
    return this.entries.size
  }

  /** Listen for state changes on `key` (loading/success/error). Returns unsubscribe. */
  subscribe(key: string, listener: FullPhewasListener): () => void {
    let set = this.listeners.get(key)
    if (!set) {
      set = new Set()
      this.listeners.set(key, set)
    }
    set.add(listener)
    return () => {
      const current = this.listeners.get(key)
      if (!current) return
      current.delete(listener)
      if (current.size === 0) this.listeners.delete(key)
    }
  }

  invalidate(key: string): void {
    if (this.entries.delete(key)) this.notify(key)
  }

  clear(): void {
    const keys = this.keys()
    this.entries.clear()
    keys.forEach((key) => this.notify(key))
  }

  /**
   * Make sure `key` has data or a request in flight. Loading/success entries are
   * reused (one shared request); a failed entry is refetched (a new visit retries).
   */
  ensure(key: string, url: string): FullPhewasEntry<R> {
    const existing = this.peek(key)
    if (existing && existing.status !== 'error') return existing
    return this.start(key, url)
  }

  /** Promise form of ensure(); rejects with the raw error on failure. */
  load(key: string, url: string): Promise<FullPhewasPayload<R>> {
    return this.ensure(key, url).promise
  }

  /**
   * Explicit retry from any subscriber: refetch unless a request is already in
   * flight. Every subscriber of `key` is notified of the new loading/result state.
   */
  retry(key: string, url: string): FullPhewasEntry<R> {
    const existing = this.peek(key)
    if (existing && existing.status === 'loading') return existing
    return this.start(key, url)
  }

  private start(key: string, url: string): FullPhewasEntry<R> {
    const promise = this.fetchWithRetry(url)
    const entry: FullPhewasEntry<R> = { status: 'loading', promise }
    this.entries.delete(key)
    this.entries.set(key, entry)
    this.evict(key)
    this.notify(key)

    promise.then(
      (data) => this.settle(key, promise, { status: 'success', promise, data }),
      (error) => this.settle(key, promise, { status: 'error', promise, error })
    )
    return entry
  }

  /** Apply a result only if it belongs to the request that is still current for `key`. */
  private settle(
    key: string,
    promise: Promise<FullPhewasPayload<R>>,
    next: FullPhewasEntry<R>
  ): void {
    const current = this.entries.get(key)
    if (!current || current.promise !== promise) return
    this.entries.set(key, next)
    this.notify(key)
  }

  private notify(key: string): void {
    const set = this.listeners.get(key)
    if (!set) return
    Array.from(set).forEach((listener) => listener())
  }

  private async fetchWithRetry(url: string): Promise<FullPhewasPayload<R>> {
    try {
      return unwrapFullPhewasResponse<R>(await this.fetcher(url))
    } catch (err) {
      if (!isRetryableFullPhewasError(err)) throw err
      await this.sleep(fullPhewasRetryDelayMs(err))
      return unwrapFullPhewasResponse<R>(await this.fetcher(url))
    }
  }

  /**
   * Drop least-recently-used entries beyond the cap, never one that has subscribers
   * or the one just started (the cache may briefly exceed the cap instead).
   */
  private evict(keep: string): void {
    if (this.entries.size <= this.maxEntries) return
    for (const key of Array.from(this.entries.keys())) {
      if (this.entries.size <= this.maxEntries) break
      if (key === keep || this.listeners.has(key)) continue
      this.entries.delete(key)
    }
  }
}
