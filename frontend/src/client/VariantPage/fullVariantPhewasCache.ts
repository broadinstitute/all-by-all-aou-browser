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

export type FullPhewasEntry<R> =
  | { status: 'loading'; promise: Promise<FullPhewasPayload<R>> }
  | { status: 'success'; promise: Promise<FullPhewasPayload<R>>; data: FullPhewasPayload<R> }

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

  invalidate(key: string): void {
    this.entries.delete(key)
  }

  clear(): void {
    this.entries.clear()
  }

  /**
   * Return the cached/in-flight promise for `key`, or start one. Concurrent callers
   * share a single request. Failures are evicted so the next call refetches.
   */
  load(key: string, url: string): Promise<FullPhewasPayload<R>> {
    const existing = this.peek(key)
    if (existing) return existing.promise

    const promise = this.fetchWithRetry(url).then(
      (data) => {
        const current = this.entries.get(key)
        if (current && current.promise === promise) {
          this.entries.set(key, { status: 'success', promise, data })
        }
        return data
      },
      (err) => {
        const current = this.entries.get(key)
        if (current && current.promise === promise) this.entries.delete(key)
        throw err
      }
    )
    this.entries.set(key, { status: 'loading', promise })
    this.evict()
    return promise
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

  private evict(): void {
    while (this.entries.size > this.maxEntries) {
      // Map iteration order is insertion order; peek() re-inserts on access (LRU).
      const oldest = this.entries.keys().next().value
      if (oldest === undefined) break
      this.entries.delete(oldest)
    }
  }
}
