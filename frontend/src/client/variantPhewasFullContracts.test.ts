import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import test from 'node:test'

import {
  FULL_PHEWAS_META_ONLY_MESSAGE,
  FULL_PHEWAS_TIMEOUT_MESSAGE,
  FULL_PHEWAS_UNAVAILABLE_MESSAGE,
} from './PhenotypeList/phewasDisplay'
import { FULL_PHEWAS_TIMEOUT_MS } from './PhenotypeList/variantPhewasMerge'

const read = (path: string) => readFileSync(join(__dirname, path), 'utf8')

const variantPhewasSource = read('VariantPage/VariantPhewas.tsx')
const hookSource = read('VariantPage/useFullVariantPhewas.ts')
const phewasSource = read('PhenotypeList/Phewas.tsx')
const pvaluePlotSource = read('PhenotypeList/PhewasPvaluePlot.tsx')
const betaPlotSource = read('PhenotypeList/PhewasBetaPlot.tsx')
const tableSource = read('PhenotypeList/PhenotypeTable.tsx')
const locusPageDataSource = read('GenePage/LocusPageData.tsx')
const locusPageLayoutSource = read('GenePage/LocusPageLayout.tsx')

test('VariantPhewas loads the full results through its own hook, outside useQuery', () => {
  assert.match(
    variantPhewasSource,
    /useFullVariantPhewas\(variantId, ancestryGroup, sequencingType\)/
  )
  assert.match(
    variantPhewasSource,
    /url: buildFastPhewasUrl\(axaouDevUrl, variantId, ancestryGroup, sequencingType\)/
  )
  assert.doesNotMatch(variantPhewasSource, /\/full/)
  assert.match(variantPhewasSource, /mergeVariantPhewasRows\(/)
  assert.match(variantPhewasSource, /joinVariantPhewasWithMetadata\(/)
  // O(n·m) find-per-row join and debug logging are gone
  assert.doesNotMatch(variantPhewasSource, /analysesMetadata\.data!\.find/)
  assert.doesNotMatch(variantPhewasSource, /console\.log/)
})

test('the hook times out, keys state per request and stays out of PouchDB', () => {
  assert.equal(FULL_PHEWAS_TIMEOUT_MS, 30000)
  assert.match(hookSource, /axios\.get\(url, \{ timeout: FULL_PHEWAS_TIMEOUT_MS \}\)/)
  assert.match(hookSource, /const current = state\.key === key \? state : stateFromCache\(key\)/)
  assert.match(hookSource, /startTransition\(/)
  assert.doesNotMatch(hookSource, /pouch|useQuery/i)
})

test('full-results status copy covers loading, failure, timeout and META-only', () => {
  assert.equal(FULL_PHEWAS_UNAVAILABLE_MESSAGE, 'Full results unavailable; showing significant hits only.')
  assert.equal(FULL_PHEWAS_TIMEOUT_MESSAGE, 'Full results timed out; showing significant hits only.')
  assert.equal(FULL_PHEWAS_META_ONLY_MESSAGE, 'Full results available for META only')
  assert.match(variantPhewasSource, /role="status" aria-live="polite"/)
  assert.match(variantPhewasSource, /<RetryButton type="button" onClick=\{onRetry\}>/)
  assert.match(variantPhewasSource, /stage === 'unsupported' && <span>\{FULL_PHEWAS_META_ONLY_MESSAGE\}<\/span>/)
})

test('significant points are emphasized only once full rows are merged', () => {
  assert.match(variantPhewasSource, /emphasizePoint=\{isFullStage \? isSignificantRow : undefined\}/)
  assert.match(variantPhewasSource, /lowQualityPoint=\{isLowQualityPhenotype\}/)
  for (const source of [pvaluePlotSource, betaPlotSource]) {
    assert.match(source, /emphasizePoint\?: \(d: Analysis\) => boolean/)
    assert.match(source, /const drawOrder = emphasisActive/)
  }
})

test('plot fade respects reduced motion and only targets the plot', () => {
  assert.match(variantPhewasSource, /\[data-phewas-stage='full'\] \[data-phewas-plot\]/)
  assert.match(variantPhewasSource, /animation: \$\{phewasFadeIn\} 300ms/)
  assert.match(variantPhewasSource, /@media \(prefers-reduced-motion: reduce\)[\s\S]*?animation: none;/)
  assert.match(phewasSource, /<PlotContainer data-phewas-plot/)
})

test('variant PheWAS draws the 5e-8 line and always reads the pvalue field', () => {
  assert.match(
    phewasSource,
    /thresholds = phewasType === 'variant' \? VARIANT_PHEWAS_THRESHOLDS : undefined/
  )
  assert.match(phewasSource, /value: VARIANT_ASSOCIATION_INCLUSION_PVALUE/)
  assert.match(phewasSource, /const pValueType = phewasType === 'variant' \? P_VALUE_SKAT_O : globalPValueType/)
  assert.match(phewasSource, /\}, \[uniquePhenotypes\.length\]\)/)
})

test('QC-flagged phenotypes carry an accessible table marker', () => {
  assert.match(tableSource, /isLowQualityPhenotype\(row\) && \(\s*<LowQualityBadge/)
  assert.match(tableSource, /aria-label=\{LOW_QUALITY_PHENOTYPE_LABEL\}/)
})

test('details pane fills the selected variant from the shared full result', () => {
  assert.match(locusPageDataSource, /useFullVariantPhewas\(variantId, ancestryGroup, sequencingType, \{\s*enabled: needsFullPhewasRow,/)
  assert.match(locusPageDataSource, /findFullPhewasRow\(fullPhewas\.rows, analysisId\)/)
  assert.match(locusPageDataSource, /withFullPhewasStats\(variant, selectedFullRow\)/)
})

test('details pane only fetches /full once primary data settled and the variant lacks a p-value', () => {
  assert.match(
    locusPageDataSource,
    /const needsFullPhewasRow = Boolean\(\s*variantId && analysisId && !anyPrimaryLoading\(\) && !selectedVariantHasPvalue\s*\)/
  )
  // decided on the un-enriched datasets, so filling the row cannot toggle the request off
  assert.match(locusPageDataSource, /baseVariantDatasets\.some\(/)
  assert.doesNotMatch(locusPageDataSource, /enabled: Boolean\(variantId && analysisId\)/)
  assert.match(locusPageLayoutSource, /selectedVariantAssociationLoading && \(/)
  assert.match(locusPageLayoutSource, /FULL_PHEWAS_ASSOCIATION_LOADING_MESSAGE/)
})
