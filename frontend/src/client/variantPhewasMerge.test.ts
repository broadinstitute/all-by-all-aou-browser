import assert from 'node:assert/strict'
import test from 'node:test'

import {
  buildFastPhewasUrl,
  buildFullPhewasUrl,
  findFullPhewasRow,
  formatVariantPhewasCount,
  isFullPhewasSupported,
  isLowQualityPhenotype,
  joinVariantPhewasWithMetadata,
  mergeVariantPhewasRows,
  pvalueRank,
  VariantPhewasApiRow,
} from './PhenotypeList/variantPhewasMerge'

type Row = VariantPhewasApiRow & { tag?: string }

const row = (phenotype: string, pvalue: number | null, extra: Partial<Row> = {}): Row => ({
  phenotype,
  pvalue,
  beta: 0.1,
  ...extra,
})

const byKey = <T extends Row>(rows: T[]) =>
  new Map(rows.map((r) => [r.phenotype || r.analysis_id, r]))

test('1. no full data returns the significant rows only', () => {
  const result = mergeVariantPhewasRows([row('A', 1e-9), row('B', 3e-8)], null)
  assert.equal(result.rows.length, 2)
  assert.equal(result.hasFull, false)
  assert.equal(result.significantCount, 2)
  assert.equal(result.testedCount, 2)
  assert.ok(result.rows.every((r) => r.source === 'significant'))
})

test('2. full adds the missing phenotypes and keeps the stronger significant row', () => {
  const result = mergeVariantPhewasRows(
    [row('A', 1e-9)],
    [row('A', 2e-9), row('C', 0.4), row('D', 0.01)]
  )
  assert.equal(result.rows.length, 3)
  assert.equal(result.hasFull, true)
  const a = byKey(result.rows).get('A')!
  assert.equal(a.pvalue, 1e-9)
  assert.equal(a.source, 'significant')
  assert.equal(result.significantCount, 1)
  assert.equal(result.testedCount, 3)
})

test('3. a weaker full value never replaces a significant hit', () => {
  const result = mergeVariantPhewasRows(
    [row('A', 1e-10, { sequencing_type: 'exome' })],
    [row('A', 0.02, { sequencing_type: 'genome' })]
  )
  assert.equal(result.rows[0].sequencing_type, 'exome')
  assert.equal(result.rows[0].pvalue, 1e-10)
  assert.equal(result.rows[0].source, 'significant')
})

test('4. a stronger full value replaces the significant row', () => {
  const result = mergeVariantPhewasRows([row('A', 4e-8)], [row('A', 1e-12)])
  assert.equal(result.rows[0].source, 'full')
  assert.equal(result.rows[0].pvalue, 1e-12)
})

test('5. ties keep the significant row', () => {
  const result = mergeVariantPhewasRows(
    [row('A', 1e-9, { sequencing_type: 'exome', beta: 0.4 })],
    [row('A', 1e-9, { sequencing_type: 'genome', beta: 0.3 })]
  )
  assert.equal(result.rows[0].sequencing_type, 'exome')
  assert.equal(result.rows[0].beta, 0.4)
  assert.equal(result.rows[0].source, 'significant')
})

test('6. p = 0 (underflow) is the strongest value', () => {
  const result = mergeVariantPhewasRows([row('A', 1e-300)], [row('A', 0)])
  assert.equal(result.rows[0].source, 'full')
  assert.equal(result.rows[0].pvalue, 0)
  assert.equal(result.rows[0].isSignificant, true)
})

test('7. null, NaN and negative p-values are weakest', () => {
  assert.equal(pvalueRank(null), Infinity)
  assert.equal(pvalueRank(NaN), Infinity)
  assert.equal(pvalueRank(-1), Infinity)
  const kept = mergeVariantPhewasRows([row('A', 1e-9)], [row('A', null)])
  assert.equal(kept.rows[0].source, 'significant')

  const fullOnly = mergeVariantPhewasRows([row('A', 1e-9)], [row('Z', null), row('B', 0.5)])
  const last = fullOnly.rows[fullOnly.rows.length - 1]
  assert.equal(last.phenotype, 'Z')
  assert.equal(last.isSignificant, false)
  assert.equal(fullOnly.testedCount, 3)
})

test('8. analysis_id is the key fallback', () => {
  const result = mergeVariantPhewasRows(
    [{ analysis_id: 'A', pvalue: 1e-9 }],
    [row('A', 0.3), row('B', 0.2)]
  )
  assert.equal(result.rows.length, 2)
  assert.equal(result.rows[0].analysis_id, 'A')
  assert.equal(result.rows[0].source, 'significant')
})

test('9. rows with no key are skipped', () => {
  const result = mergeVariantPhewasRows([{ pvalue: 1e-9 }], [{ pvalue: 0.1 }, row('B', 0.2)])
  assert.equal(result.rows.length, 1)
  assert.equal(result.rows[0].phenotype, 'B')
})

test('10. duplicate keys within full collapse to the lowest p', () => {
  const result = mergeVariantPhewasRows(
    [],
    [row('A', 0.3, { sequencing_type: 'exome' }), row('A', 0.01, { sequencing_type: 'genome' }), row('A', 0.2)]
  )
  assert.equal(result.rows.length, 1)
  assert.equal(result.rows[0].pvalue, 0.01)
  assert.equal(result.rows[0].sequencing_type, 'genome')
})

test('11. output is sorted by p then key, inputs are not mutated', () => {
  const sig = Object.freeze([Object.freeze(row('M', 1e-9))]) as readonly Row[]
  const full = Object.freeze([
    Object.freeze(row('C', 0.5)),
    Object.freeze(row('B', 0.5)),
    Object.freeze(row('M', 0.9)),
    Object.freeze(row('A', 0.001)),
  ]) as readonly Row[]
  const result = mergeVariantPhewasRows(sig, full)
  assert.deepEqual(
    result.rows.map((r) => r.phenotype),
    ['M', 'A', 'B', 'C']
  )
  assert.equal((sig[0] as any).isSignificant, undefined)
  assert.equal((full[0] as any).source, undefined)
  assert.deepEqual(
    mergeVariantPhewasRows(sig, [...full].reverse()).rows.map((r) => r.phenotype),
    ['M', 'A', 'B', 'C']
  )
})

test('12. the significance threshold is strict (p < 5e-8)', () => {
  const result = mergeVariantPhewasRows([], [row('A', 5e-8), row('B', 4.99e-8)])
  assert.equal(byKey(result.rows).get('A')!.isSignificant, false)
  assert.equal(byKey(result.rows).get('B')!.isSignificant, true)
})

test('13. metadata join attaches names via a Map and drops unknown phenotypes', () => {
  const merged = mergeVariantPhewasRows(
    [row('A', 1e-9, { beta: 0.4 })],
    [row('A', 0.2), row('UNKNOWN', 0.1)]
  )
  const joined = joinVariantPhewasWithMetadata(merged.rows, [
    { analysis_id: 'A', description: 'Asthma', category: 'Respiratory' },
    { analysis_id: 'B', description: 'Other', category: 'X' },
  ])
  assert.equal(joined.length, 1)
  assert.equal(joined[0].description, 'Asthma')
  assert.equal(joined[0].category, 'Respiratory')
  assert.equal(joined[0].BETA, 0.4)
  assert.equal(joined[0].phenocode, 'A')
  assert.equal(joined[0].analysis_id, 'A')
  assert.equal(joined[0].pvalue, 1e-9)
  assert.equal(joined[0].isSignificant, true)
  assert.equal(joined[0].source, 'significant')

  const n = 3400
  const rows = Array.from({ length: n }, (_, i) => row(`P${i}`, (i + 1) / n))
  const meta = Array.from({ length: n }, (_, i) => ({ analysis_id: `P${n - 1 - i}`, description: `d${i}` }))
  const start = process.hrtime.bigint()
  const big = joinVariantPhewasWithMetadata(rows, meta)
  const elapsedMs = Number(process.hrtime.bigint() - start) / 1e6
  assert.equal(big.length, n)
  assert.ok(elapsedMs < 50, `join took ${elapsedMs} ms`)
})

test('14. findFullPhewasRow finds by phenotype or analysis_id', () => {
  const rows: Row[] = [row('A', 0.1), { analysis_id: 'B', pvalue: 0.2 }]
  assert.equal(findFullPhewasRow(rows, 'A')?.pvalue, 0.1)
  assert.equal(findFullPhewasRow(rows, 'B')?.pvalue, 0.2)
  assert.equal(findFullPhewasRow(rows, 'C'), undefined)
  assert.equal(findFullPhewasRow(null, 'A'), undefined)
  assert.equal(findFullPhewasRow(rows, null), undefined)
})

test('15. count copy for partial, full, zero, singular and thousands', () => {
  assert.equal(
    formatVariantPhewasCount({ significantCount: 4, testedCount: 4, hasFull: false }),
    '4 significant associations (p < 5 × 10⁻⁸)'
  )
  assert.equal(
    formatVariantPhewasCount({ significantCount: 1, testedCount: 1, hasFull: false }),
    '1 significant association (p < 5 × 10⁻⁸)'
  )
  assert.equal(
    formatVariantPhewasCount({ significantCount: 4, testedCount: 3555, hasFull: true }),
    '4 significant of 3,555 phenotypes tested'
  )
  assert.equal(
    formatVariantPhewasCount({ significantCount: 0, testedCount: 3412, hasFull: true }),
    '0 significant of 3,412 phenotypes tested'
  )
  assert.equal(
    formatVariantPhewasCount({ significantCount: 1, testedCount: 1, hasFull: true }),
    '1 significant of 1 phenotype tested'
  )
})

test('16. URL builders encode ancestry_group and sequencing_type', () => {
  assert.equal(
    buildFullPhewasUrl('/api', 'chr11-1219991-G-T', 'meta', 'exomes_and_genomes'),
    '/api/variants/associations/phewas/chr11-1219991-G-T/full?ancestry_group=meta&sequencing_type=exomes_and_genomes'
  )
  assert.equal(
    buildFullPhewasUrl('/api', '1-2-A-C', 'me ta&x=1', 'a/b'),
    '/api/variants/associations/phewas/1-2-A-C/full?ancestry_group=me%20ta%26x%3D1&sequencing_type=a%2Fb'
  )
  assert.equal(
    buildFastPhewasUrl('/api', 'chr11-1219991-G-T', 'afr', 'genomes'),
    '/api/variants/associations/phewas/chr11-1219991-G-T?ancestry_group=afr&sequencing_type=genomes'
  )
})

test('full results are META-only in v1 and hq_pheno=false is flagged', () => {
  assert.equal(isFullPhewasSupported('meta'), true)
  assert.equal(isFullPhewasSupported('afr'), false)
  assert.equal(isFullPhewasSupported(undefined), false)
  assert.equal(isLowQualityPhenotype({ hq_pheno: false }), true)
  assert.equal(isLowQualityPhenotype({ hq_pheno: true }), false)
  assert.equal(isLowQualityPhenotype({}), false)
})

test('a kept significant row gains the full row QC flag and MT-only fields', () => {
  const fastRow = row('A', 1e-9, { sequencing_type: 'exome', ancestry: 'meta', beta: 0.4 }) as any
  const fullRow = row('A', 1e-9, {
    sequencing_type: 'genome',
    ancestry: 'meta',
    beta: 0.39,
    se: 0.05,
    af: 0.01,
    hq_pheno: false,
    neg_log10_p: 9,
  }) as any
  Object.assign(fullRow, { n: 400000, n_pops: 6, af_cases: 0.02, af_controls: 0.01, q: 1.2, pvalue_het: 0.3, hq_exp_ac: true })

  const tie = mergeVariantPhewasRows<any>([fastRow], [fullRow]).rows[0]
  // winner fields untouched
  assert.equal(tie.source, 'significant')
  assert.equal(tie.pvalue, 1e-9)
  assert.equal(tie.beta, 0.4)
  assert.equal(tie.sequencing_type, 'exome')
  assert.equal(tie.se, undefined)
  // extras from the full row
  assert.equal(tie.hq_pheno, false)
  assert.equal(isLowQualityPhenotype(tie), true)
  assert.equal(tie.n, 400000)
  assert.equal(tie.n_pops, 6)
  assert.equal(tie.af_cases, 0.02)
  assert.equal(tie.af_controls, 0.01)
  assert.equal(tie.q, 1.2)
  assert.equal(tie.pvalue_het, 0.3)
  assert.equal(tie.hq_exp_ac, true)
  assert.equal(tie.neg_log10_p, 9)

  // weaker full row: extras overlay, but its neg_log10_p does not describe the kept p
  const weaker = mergeVariantPhewasRows<any>(
    [row('A', 1e-10)],
    [row('A', 0.02, { hq_pheno: false, neg_log10_p: 1.7 })]
  ).rows[0]
  assert.equal(weaker.pvalue, 1e-10)
  assert.equal(weaker.hq_pheno, false)
  assert.equal(weaker.neg_log10_p, undefined)

  // the strongest of duplicate full rows supplies the extras
  const dup = mergeVariantPhewasRows<any>(
    [row('A', 1e-12)],
    [row('A', 0.5, { hq_pheno: true }), row('A', 1e-8, { hq_pheno: false })]
  ).rows[0]
  assert.equal(dup.hq_pheno, false)
})

test('without a full row a significant row is unchanged', () => {
  const r = mergeVariantPhewasRows<any>([row('A', 1e-9)], [row('B', 0.1, { hq_pheno: false })])
    .rows.find((x: any) => x.phenotype === 'A')
  assert.equal(r.hq_pheno, undefined)
})
