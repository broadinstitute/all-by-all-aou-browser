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

interface KeyedState {
  key: string | null
  status: FullVariantPhewasStatus
  payload: FullPhewasPayload<FullVariantPhewasRow> | null
  error: FullPhewasError | null
}

const stateFromCache = (key: string | null): KeyedState => {
  if (!key) return { key, status: 'idle', payload: null, error: null }
  const entry = fullPhewasCache.peek(key)
  if (entry?.status === 'success') return { key, status: 'success', payload: entry.data, error: null }
  return { key, status: 'loading', payload: null, error: null }
}

/**
 * Load every phenotype's association for one variant (slow Hail MT path), separately
 * from the fast significant-only query so it never blocks first render.
 * State is keyed by request: a variant/ancestry/sequencing change resets to loading
 * and late responses for an old key are ignored.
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

  const [state, setState] = useState<KeyedState>(() => stateFromCache(key))
  const [attempt, setAttempt] = useState(0)

  useEffect(() => {
    if (!key || !variantId) return undefined
    const cached = fullPhewasCache.peek(key)
    if (cached?.status === 'success') {
      setState({ key, status: 'success', payload: cached.data, error: null })
      return undefined
    }

    let cancelled = false
    setState({ key, status: 'loading', payload: null, error: null })
    fullPhewasCache
      .load(key, buildFullPhewasUrl(axaouDevUrl, variantId, ancestryGroup, sequencingType))
      .then(
        (payload) => {
          if (cancelled) return
          // ~3,500 rows re-render the plot and table; keep hover/scroll responsive.
          startTransition(() => {
            setState({ key, status: 'success', payload, error: null })
          })
        },
        (err) => {
          if (cancelled) return
          setState({ key, status: 'error', payload: null, error: classifyFullPhewasError(err) })
        }
      )
    return () => {
      cancelled = true
    }
    // variantId/ancestryGroup/sequencingType are encoded in key
  }, [key, attempt])

  const retry = useCallback(() => {
    if (key) fullPhewasCache.invalidate(key)
    setAttempt((n) => n + 1)
  }, [key])

  // Never expose a previous key's state, even for the render before the effect runs.
  const current = state.key === key ? state : stateFromCache(key)

  return {
    status: current.status,
    rows: current.status === 'success' && current.payload ? current.payload.rows : null,
    payload: current.status === 'success' ? current.payload : null,
    error: current.error,
    isTimeout: Boolean(current.error?.isTimeout),
    supported,
    retry,
  }
}

/** Test/dev hook: drop all cached full PheWAS responses. */
export const clearFullVariantPhewasCache = () => fullPhewasCache.clear()
