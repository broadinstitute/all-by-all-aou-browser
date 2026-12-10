import axios from 'axios'
import { startTransition, useCallback, useEffect, useState } from 'react'

import { axaouDevUrl } from '../Query'
import {
  buildFullPhewasUrl,
  FULL_PHEWAS_TIMEOUT_MS,
  isFullPhewasSupported,
  VariantPhewasApiRow,
} from '../PhenotypeList/variantPhewasMerge'
import {
  classifyFullPhewasError,
  FullPhewasCache,
  FullPhewasEntry,
  FullPhewasError,
  FullPhewasPayload,
  fullPhewasRequestKey,
} from './fullVariantPhewasCache'

/** Full variant PheWAS row (P2 `/phewas/:variantId/full` contract). */
export interface FullVariantPhewasRow extends VariantPhewasApiRow {
  phenotype: string
  pvalue: number
  neg_log10_p?: number
  n?: number | null
  n_pops?: number | null
  hq_exp_ac?: number | boolean | null
  af_cases?: number | null
  af_controls?: number | null
  q?: number | null
  pvalue_het?: number | null
  hq_pheno?: boolean
}

export type FullVariantPhewasStatus = 'idle' | 'loading' | 'success' | 'error'

export interface FullVariantPhewasState {
  status: FullVariantPhewasStatus
  /** Full rows for the current request key only; null unless status === 'success'. */
  rows: FullVariantPhewasRow[] | null
  payload: FullPhewasPayload<FullVariantPhewasRow> | null
  error: FullPhewasError | null
  isTimeout: boolean
  /** False when the active ancestry has no full results (v1: META only). */
  supported: boolean
  retry: () => void
}

// Module-level: shared by VariantPhewas and the association details pane, so
// one request serves both and revisits within the session are instant.
const fullPhewasCache = new FullPhewasCache<FullVariantPhewasRow>(async (url) => {
  const response = await axios.get(url, { timeout: FULL_PHEWAS_TIMEOUT_MS })
  return response.data
})

type CacheEntry = FullPhewasEntry<FullVariantPhewasRow>

interface KeyedState {
  key: string | null
  /** Snapshot of the shared cache entry for `key` (undefined = not started). */
  entry: CacheEntry | undefined
}

const stateFromCache = (key: string | null): KeyedState => ({
  key,
  entry: key ? fullPhewasCache.peek(key) : undefined,
})

/**
 * Load every phenotype's association for one variant (slow Hail MT path), separately
 * from the fast significant-only query so it never blocks first render.
 *
 * The module cache entry is the source of truth: every instance on the same key
 * (VariantPhewas and the details pane) subscribes to it, so one request, one error
 * and one retry are shared. A key change (variant/ancestry/sequencing) shows only
 * that key's entry, so rows never cross variants.
 */
export function useFullVariantPhewas(
  variantId: string | null | undefined,
  ancestryGroup: string,
  sequencingType: string,
  { enabled = true }: { enabled?: boolean } = {}
): FullVariantPhewasState {
  const supported = isFullPhewasSupported(ancestryGroup)
  const key =
    enabled && variantId && supported
      ? fullPhewasRequestKey(variantId, ancestryGroup, sequencingType)
      : null
  const url =
    key && variantId ? buildFullPhewasUrl(axaouDevUrl, variantId, ancestryGroup, sequencingType) : null

  const [state, setState] = useState<KeyedState>(() => stateFromCache(key))

  useEffect(() => {
    if (!key || !url) {
      setState(stateFromCache(null))
      return undefined
    }
    const sync = () => {
      const next = stateFromCache(key)
      if (next.entry?.status === 'success') {
        // ~3,500 rows re-render the plot and table; keep hover/scroll responsive.
        startTransition(() => setState(next))
      } else {
        setState(next)
      }
    }
    const unsubscribe = fullPhewasCache.subscribe(key, sync)
    fullPhewasCache.ensure(key, url) // notifies (and syncs) only if it starts a request
    sync()
    return unsubscribe
  }, [key, url])

  const retry = useCallback(() => {
    if (key && url) fullPhewasCache.retry(key, url)
  }, [key, url])

  // Never expose a previous key's state, even for the render before the effect runs.
  const current = state.key === key ? state : stateFromCache(key)
  const entry = current.entry
  const status: FullVariantPhewasStatus = !key
    ? 'idle'
    : entry?.status === 'success'
      ? 'success'
      : entry?.status === 'error'
        ? 'error'
        : 'loading'
  const error = entry?.status === 'error' ? classifyFullPhewasError(entry.error) : null

  return {
    status,
    rows: entry?.status === 'success' ? entry.data.rows : null,
    payload: entry?.status === 'success' ? entry.data : null,
    error,
    isTimeout: Boolean(error?.isTimeout),
    supported,
    retry,
  }
}

/** Test/dev hook: drop all cached full PheWAS responses. */
export const clearFullVariantPhewasCache = () => fullPhewasCache.clear()
