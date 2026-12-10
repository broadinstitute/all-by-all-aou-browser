/**
 * Pure helpers for the two-stage variant PheWAS: significant rows (fast,
 * ClickHouse) arrive first, the full row (every tested phenotype, Hail MT)
 * is merged in later.
 *
 * Keep this module free of React, axios and window so node:test can load it.
 */
import { VARIANT_ASSOCIATION_INCLUSION_PVALUE } from './phewasDisplay'

/** Client-side timeout for the full PheWAS request. */
export const FULL_PHEWAS_TIMEOUT_MS = 30000

export interface VariantPhewasApiRow {
  variant_id?: string
  locus?: unknown
  ref?: string
  alt?: string
  pvalue: number | null
  beta?: number | null
  se?: number | null
  af?: number | null
  phenotype?: string
  analysis_id?: string
  ancestry?: string
  sequencing_type?: string
  hq_pheno?: boolean
  neg_log10_p?: number | null
}

export type PhewasRowSource = 'significant' | 'full'

export type MergedPhewasRow<R> = R & { isSignificant: boolean; source: PhewasRowSource }

export interface MergeVariantPhewasResult<R> {
  rows: MergedPhewasRow<R>[]
  significantCount: number
  testedCount: number
  hasFull: boolean
}

export const phewasRowKey = (row: { phenotype?: string | null; analysis_id?: string | null }): string | null =>
  row.phenotype || row.analysis_id || null

/** Strength order: lower p wins; p === 0 (underflow) is strongest; null/NaN/negative = weakest (+Inf). */
export const pvalueRank = (p: number | null | undefined): number =>
  typeof p === 'number' && Number.isFinite(p) && p >= 0 ? p : Number.POSITIVE_INFINITY

const compareKeys = (a: string, b: string): number => (a < b ? -1 : a > b ? 1 : 0)

/** Fields decided by the merge winner; never taken from the losing full row. */
const WINNER_FIELDS = new Set([
  'variant_id',
  'locus',
  'ref',
  'alt',
  'pvalue',
  'beta',
  'se',
  'af',
  'phenotype',
  'analysis_id',
  'ancestry',
  'sequencing_type',
  'neg_log10_p',
  'isSignificant',
  'source',
])

/**
 * Copy the full row's extra fields (hq_pheno, n, n_pops, af_cases, ...) onto a kept
 * significant row. neg_log10_p is copied only when both rows carry the same p.
 */
function overlayFullRowExtras<R extends VariantPhewasApiRow>(kept: R, fullRow: R): R {
  const out = { ...kept } as Record<string, unknown>
  Object.entries(fullRow).forEach(([field, value]) => {
    if (value !== undefined && !WINNER_FIELDS.has(field)) out[field] = value
  })
  if (fullRow.neg_log10_p != null && fullRow.pvalue === kept.pvalue) {
    out.neg_log10_p = fullRow.neg_log10_p
  }
  return out as R
}

/**
 * Merge significant rows with the full row for the same variant.
 * Per phenotype the strictly stronger p-value wins; ties keep the significant row.
 */
export function mergeVariantPhewasRows<R extends VariantPhewasApiRow>(
  significant: readonly R[],
  full: readonly R[] | null | undefined,
  threshold: number = VARIANT_ASSOCIATION_INCLUSION_PVALUE
): MergeVariantPhewasResult<R> {
  const byKey = new Map<string, { row: R; source: PhewasRowSource }>()
  // Strongest full row per key, kept even when a significant row wins, so its
  // MT-only fields (hq_pheno, n, af_cases, ...) are not lost.
  const fullByKey = new Map<string, R>()

  const insert = (row: R, source: PhewasRowSource) => {
    const key = phewasRowKey(row)
    if (!key) return
    const existing = byKey.get(key)
    if (!existing || pvalueRank(row.pvalue) < pvalueRank(existing.row.pvalue)) {
      byKey.set(key, { row, source })
    }
  }

  significant.forEach((row) => insert(row, 'significant'))
  if (full) {
    full.forEach((row) => {
      insert(row, 'full')
      const key = phewasRowKey(row)
      if (!key) return
      const best = fullByKey.get(key)
      if (!best || pvalueRank(row.pvalue) < pvalueRank(best.pvalue)) fullByKey.set(key, row)
    })
  }

  const keyed = Array.from(byKey.entries()).map(([key, { row, source }]) => {
    const fullRow = source === 'significant' ? fullByKey.get(key) : undefined
    return {
      key,
      rank: pvalueRank(row.pvalue),
      row: {
        ...(fullRow ? overlayFullRowExtras(row, fullRow) : row),
        isSignificant: pvalueRank(row.pvalue) < threshold,
        source,
      } as MergedPhewasRow<R>,
    }
  })

  keyed.sort((a, b) => (a.rank === b.rank ? compareKeys(a.key, b.key) : a.rank < b.rank ? -1 : 1))

  const rows = keyed.map(({ row }) => row)
  return {
    rows,
    significantCount: rows.filter((row) => row.isSignificant).length,
    testedCount: rows.length,
    hasFull: Array.isArray(full),
  }
}

interface AnalysisMetadataLike {
  analysis_id: string
}

/**
 * Attach analysis metadata (description, category, ...) to each row with a single
 * Map index. Rows whose phenotype is unknown to the metadata are dropped.
 */
export function joinVariantPhewasWithMetadata<
  R extends VariantPhewasApiRow & { isSignificant?: boolean; source?: PhewasRowSource },
  M extends AnalysisMetadataLike
>(rows: readonly R[], analysesMetadata: readonly M[]) {
  const metadataById = new Map<string, M>()
  analysesMetadata.forEach((meta) => metadataById.set(meta.analysis_id, meta))

  const joined: Array<
    R &
      M & {
        analysis_id: string
        phenocode: string
        BETA: number | null | undefined
        pvalue: number | null
      }
  > = []
  rows.forEach((row) => {
    const key = phewasRowKey(row)
    const meta = key ? metadataById.get(key) : undefined
    if (!meta) return
    joined.push({
      ...row,
      ...meta,
      analysis_id: meta.analysis_id,
      phenocode: meta.analysis_id,
      BETA: row.beta,
      pvalue: row.pvalue,
      ...(row.isSignificant !== undefined ? { isSignificant: row.isSignificant } : {}),
      ...(row.source !== undefined ? { source: row.source } : {}),
    })
  })
  return joined
}

export function findFullPhewasRow<R extends VariantPhewasApiRow>(
  rows: readonly R[] | null | undefined,
  analysisId: string | null | undefined
): R | undefined {
  if (!rows || !analysisId) return undefined
  return rows.find((row) => phewasRowKey(row) === analysisId)
}

const formatCount = (n: number): string => n.toLocaleString('en-US')

/**
 * Count line copy. Partial (significant-only) results describe the cutoff;
 * full results report significant of tested.
 */
export function formatVariantPhewasCount({
  significantCount,
  testedCount,
  hasFull,
}: {
  significantCount: number
  testedCount: number
  hasFull: boolean
}): string {
  if (!hasFull) {
    const noun = significantCount === 1 ? 'association' : 'associations'
    return `${formatCount(significantCount)} significant ${noun} (p < 5 × 10⁻⁸)`
  }
  const noun = testedCount === 1 ? 'phenotype' : 'phenotypes'
  return `${formatCount(significantCount)} significant of ${formatCount(testedCount)} ${noun} tested`
}

const encode = encodeURIComponent

export function buildFullPhewasUrl(
  base: string,
  variantId: string,
  ancestryGroup: string,
  sequencingType: string
): string {
  return `${base}/variants/associations/phewas/${encode(variantId)}/full?ancestry_group=${encode(
    ancestryGroup
  )}&sequencing_type=${encode(sequencingType)}`
}

/** Fast (significant-only) endpoint, filtered server-side to the active ancestry/sequencing type. */
export function buildFastPhewasUrl(
  base: string,
  variantId: string,
  ancestryGroup: string,
  sequencingType: string
): string {
  return `${base}/variants/associations/phewas/${encode(variantId)}?ancestry_group=${encode(
    ancestryGroup
  )}&sequencing_type=${encode(sequencingType)}`
}

/** v1 scope: the full variant PheWAS exists only for META. */
export const FULL_PHEWAS_ANCESTRIES: readonly string[] = ['meta']

export const isFullPhewasSupported = (ancestryGroup: string | null | undefined): boolean =>
  Boolean(ancestryGroup && FULL_PHEWAS_ANCESTRIES.includes(ancestryGroup))

export const isLowQualityPhenotype = (row: { hq_pheno?: boolean | null } | null | undefined): boolean =>
  row?.hq_pheno === false
