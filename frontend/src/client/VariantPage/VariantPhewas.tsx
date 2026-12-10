/* eslint-disable no-shadow */
/* eslint-disable camelcase */
//
import { Button } from '@gnomad/ui'
import { useQuery } from '@axaou/ui'
import React from 'react'
import { withSize } from 'react-sizeme'
import { useRecoilState, useRecoilValue, useSetRecoilState } from 'recoil'
import styled, { keyframes } from 'styled-components'
import { getPhenotypeColumns } from '../PhenotypeList/PhenotypeTable'
import { modifyCategoryColor } from '../PhenotypeList/phenotypeUtils'
import Phewas from '../PhenotypeList/Phewas'
import {
  FULL_PHEWAS_LOADING_MESSAGE,
  FULL_PHEWAS_META_ONLY_MESSAGE,
  FULL_PHEWAS_TIMEOUT_MESSAGE,
  FULL_PHEWAS_UNAVAILABLE_MESSAGE,
  shouldRenderVariantPhewas,
  VARIANT_ASSOCIATION_EMPTY_MESSAGE,
} from '../PhenotypeList/phewasDisplay'
import {
  buildFastPhewasUrl,
  formatVariantPhewasCount,
  isLowQualityPhenotype,
  joinVariantPhewasWithMetadata,
  mergeVariantPhewasRows,
  VariantPhewasApiRow,
} from '../PhenotypeList/variantPhewasMerge'
import { useFullVariantPhewas } from './useFullVariantPhewas'
import { getVariantPhewasLayoutMode } from '../PhenotypeList/phewasLayout'
import { axaouDevUrl, cacheEnabled, pouchDbName } from '../Query'
import {
  ancestryGroupAtom,
  AncestryGroupCodes,
  burdenSetAtom,
  hoveredAnalysisAtom,
  phewasOptsAtom,
  resultLayoutAtom,
  selectedAnalyses,
  selectedAnalysesColorsSelector,
  sequencingTypeAtom,
  showSelectAnalysesOnlyAtom,
  useToggleSelectedAnalysis,
  variantIdAtom,
} from '../sharedState'
import { AnalysisCategories, AnalysisMetadata, MissingVariantFieldsGenePage, VariantAnnotations, VariantAssociations, VariantJoined } from '../types'
import {
  ColorMarker,
  DocumentTitle,
  HalfPage,
  Spinner,
  StatusMessage,
  TinySpinner,
} from '../UserInterface'
import { addVariantIdsToList, annotateWorstConsequence, genericMerge } from '../utils'
import { getConsequenceColor } from '../VariantList/variantTableColumns'
import { hoveredVariantAtom } from '../variantState'
import { useAppNavigation } from '../hooks/useAppNavigation'

const Container = styled(HalfPage)`
  h3 {
    width: 100%;
  }
`

const VariantWorkspaceTitle = styled.h1`
  width: 100%;
  margin: 0 0 4px;
  font-size: 20px;
`

const VariantAssociationsSection = styled.section`
  width: 100%;
`

const VariantAssociationCount = styled.p`
  width: 100%;
  font-size: 14px;
`

const EmptyAssociationsCallout = styled.p`
  width: 100%;
  box-sizing: border-box;
  margin: 4px 0 12px;
  padding: 10px 12px;
  border: 1px solid ${(props) => props.theme.border};
  border-radius: 4px;
  background: ${(props) => props.theme.surfaceAlt};
  color: ${(props) => props.theme.textMuted};
  font-size: 14px;
  line-height: 1.4;
`

/** Small, muted inline status for the full (all phenotypes) results stage. */
const FullPhewasNote = styled.span`
  display: inline-flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 6px;
  margin-left: 8px;
  color: ${(props) => props.theme.textMuted};
  font-size: 13px;
  font-weight: normal;

  &:empty {
    display: none;
  }
`

const RetryButton = styled.button`
  padding: 0;
  border: none;
  background: none;
  color: var(--theme-primary, #262262);
  cursor: pointer;
  font-size: inherit;
  text-decoration: underline;

  &:focus-visible {
    outline: 2px solid var(--theme-primary, #262262);
    outline-offset: 2px;
  }
`

const phewasFadeIn = keyframes`
  from { opacity: 0.35; }
  to { opacity: 1; }
`

/** Fade only the plot area (not the table) in when the full rows arrive. */
const PhewasStageContainer = styled.div`
  width: 100%;

  &[data-phewas-stage='full'] [data-phewas-plot] {
    animation: ${phewasFadeIn} 300ms ease-out;
  }

  @media (prefers-reduced-motion: reduce) {
    &[data-phewas-stage='full'] [data-phewas-plot] {
      animation: none;
    }
  }
`

type FullPhewasStage = 'unsupported' | 'partial-loading' | 'partial-error' | 'full'

const isSignificantRow = (d: { isSignificant?: boolean }) => Boolean(d.isSignificant)
const lowQualityPointNote = (d: { hq_pheno?: boolean }) =>
  isLowQualityPhenotype(d) ? 'Low-quality phenotype (QC)' : null

const FullPhewasStatus = ({
  stage,
  isTimeout,
  onRetry,
}: {
  stage: FullPhewasStage
  isTimeout: boolean
  onRetry: () => void
}) => (
  <FullPhewasNote role="status" aria-live="polite" data-full-phewas-stage={stage}>
    {stage === 'partial-loading' && (
      <TinySpinner as="span" style={{ marginLeft: 0 }}>
        {FULL_PHEWAS_LOADING_MESSAGE}
      </TinySpinner>
    )}
    {stage === 'partial-error' && (
      <>
        <span>{isTimeout ? FULL_PHEWAS_TIMEOUT_MESSAGE : FULL_PHEWAS_UNAVAILABLE_MESSAGE}</span>
        <RetryButton type="button" onClick={onRetry}>
          Retry
        </RetryButton>
      </>
    )}
    {stage === 'unsupported' && <span>{FULL_PHEWAS_META_ONLY_MESSAGE}</span>}
  </FullPhewasNote>
)

const VariantInfoWrapper = styled.div`
  width: 100%;
  margin-top: 4px;
  margin-bottom: 12px;
`;

const CompactHeader = styled.div`
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 8px 20px;
  font-size: 14px;
`;

const InfoItem = styled.span`
  color: ${(props) => props.theme.textMuted};

  strong {
    color: ${(props) => props.theme.text};
    font-weight: 500;
  }
`;

const DetailsToggle = styled.button`
  background: none;
  border: none;
  color: var(--theme-primary, #262262);
  cursor: pointer;
  font-size: 13px;
  padding: 0;

  &:hover {
    text-decoration: underline;
  }
`;

const DetailsPanel = styled.div`
  background: ${(props) => props.theme.surfaceAlt};
  border: 1px solid ${(props) => props.theme.border};
  border-radius: 4px;
  padding: 12px 16px;
  margin-top: 8px;
  font-size: 13px;
`;

const DetailsGrid = styled.div`
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
  gap: 8px 24px;
`;

const DetailItem = styled.div`
  display: flex;
  align-items: baseline;
  gap: 12px;

  .label {
    color: ${(props) => props.theme.textMuted};
    font-size: 11px;
    text-transform: uppercase;
    letter-spacing: 0.5px;
    min-width: 90px;
    flex-shrink: 0;
  }

  .value {
    color: ${(props) => props.theme.text};
    font-weight: 500;
    font-family: monospace;
    font-size: 12px;
  }
`;

const LinksRow = styled.div`
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 12px;
  padding-top: 12px;
  border-top: 1px solid ${(props) => props.theme.border};
`;

const LinkChip = styled.a`
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 5px 10px;
  background: ${(props) => props.theme.surface};
  border: 1px solid ${(props) => props.theme.border};
  border-radius: 16px;
  color: var(--theme-primary, #262262);
  font-size: 12px;
  font-weight: 500;
  text-decoration: none;
  transition: all 0.15s ease;

  &:hover {
    background: #e3f2fd;
    border-color: var(--theme-primary, #262262);
    text-decoration: none;
  }

  &::after {
    content: '↗';
    font-size: 10px;
    opacity: 0.7;
  }
`;

interface VariantInfoProps {
  variantData: VariantAnnotations & MissingVariantFieldsGenePage
}

const VariantInfo: React.FC<VariantInfoProps> = ({ variantData }) => {
  const [showDetails, setShowDetails] = React.useState(false);
  const consequenceColor = getConsequenceColor(variantData.consequence);

  return (
    <VariantInfoWrapper>
      <CompactHeader>
        <InfoItem><strong>{variantData.gene_symbol}</strong></InfoItem>
        {variantData.consequence && (
          <InfoItem style={{ display: 'inline-flex', alignItems: 'baseline' }}>
            <ColorMarker color={consequenceColor} style={{ position: 'relative', top: '1px' }} />
            {variantData.consequence.replace(/_/g, ' ')}
          </InfoItem>
        )}
        {variantData.hgvsp && (
          <InfoItem style={{ fontFamily: 'monospace', fontSize: 13 }}>
            {(variantData.hgvsp || '').split(':')[1]}
          </InfoItem>
        )}
        <InfoItem>
          {variantData.locus?.contig || ''}:{variantData.locus?.position?.toLocaleString()}
        </InfoItem>
        <DetailsToggle onClick={() => setShowDetails(!showDetails)}>
          {showDetails ? 'Hide details' : 'More details'}
        </DetailsToggle>
      </CompactHeader>

      {showDetails && (
        <DetailsPanel>
          <DetailsGrid>
            {variantData.hgvsc && (
              <DetailItem>
                <span className="label">HGVSc</span>
                <span className="value">{(variantData.hgvsc || '').split(':')[1]}</span>
              </DetailItem>
            )}
            <DetailItem>
              <span className="label">Gene ID</span>
              <span className="value">{variantData.gene_id}</span>
            </DetailItem>
            <DetailItem>
              <span className="label">AC / AN</span>
              <span className="value">
                {variantData.allele_count?.toLocaleString() ?? '—'} / {variantData.allele_number?.toLocaleString() ?? '—'}
              </span>
            </DetailItem>
            <DetailItem>
              <span className="label">Allele Freq</span>
              <span className="value">
                {variantData.allele_frequency != null
                  ? Number(variantData.allele_frequency).toExponential(3)
                  : '—'}
              </span>
            </DetailItem>
            <DetailItem>
              <span className="label">Hom Count</span>
              <span className="value">{variantData.homozygote_count?.toLocaleString() ?? '—'}</span>
            </DetailItem>
            <DetailItem>
              <span className="label">Ancestry</span>
              <span className="value">{variantData.ancestry_group?.toUpperCase() || '—'}</span>
            </DetailItem>
            {variantData.polyphen2 && (
              <DetailItem>
                <span className="label">PolyPhen</span>
                <span className="value">{variantData.polyphen2}</span>
              </DetailItem>
            )}
            {variantData.lof && (
              <DetailItem>
                <span className="label">LOFTEE</span>
                <span className="value">{variantData.lof}</span>
              </DetailItem>
            )}
          </DetailsGrid>
          <LinksRow>
            <LinkChip
              href={`https://gnomad.broadinstitute.org/variant/${variantData.variant_id}?dataset=gnomad_r4`}
              target="_blank"
              rel="noopener noreferrer"
            >
              gnomAD
            </LinkChip>
            <LinkChip
              href={`https://genome.ucsc.edu/cgi-bin/hgTracks?db=hg38&position=chr${variantData.locus?.contig}%3A${variantData.locus?.position}`}
              target="_blank"
              rel="noopener noreferrer"
            >
              UCSC
            </LinkChip>
            <LinkChip
              href={`https://databrowser.researchallofus.org/snvindel-variants/${variantData.gene_symbol}`}
              target="_blank"
              rel="noopener noreferrer"
            >
              AoU Data Browser
            </LinkChip>
          </LinksRow>
        </DetailsPanel>
      )}
    </VariantInfoWrapper>
  );
};


type VariantPhewasProps = {
  layout?: 'standalone' | 'composed'
  size?: { width: number; height: number }
}

const ConnectedVariantPhewas = ({
  size,
  layout = 'standalone',
}: VariantPhewasProps & { size: { width: number; height: number } }) => {
  const { width } = size

  const analyses = useRecoilValue(selectedAnalyses)
  const variantId = useRecoilValue(variantIdAtom)
  const [burdenSet, setBurdenSet] = useRecoilState(burdenSetAtom)
  const toggleSelectedAnalysis = useToggleSelectedAnalysis()
  const resultLayout = useRecoilValue(resultLayoutAtom)
  const showPhewasControls = useRecoilValue(phewasOptsAtom)
  const analysesColors = useRecoilValue(selectedAnalysesColorsSelector)
  const showSelectAnalysesOnly = useRecoilValue(showSelectAnalysesOnlyAtom)
  const [ancestryGroup, setAncestryGroup] = useRecoilState(ancestryGroupAtom)
  const sequencingType = useRecoilValue(sequencingTypeAtom)
  const setHoveredVariant = useSetRecoilState(hoveredVariantAtom)
  const setHoveredAnalysis = useSetRecoilState(hoveredAnalysisAtom)
  const { goToAssociation } = useAppNavigation()

  interface Data {
    variantAssociations: VariantAssociations[]
    variantAnnotations: VariantAnnotations[]
    analysesMetadata: AnalysisMetadata[]
    categories: AnalysisCategories[]
  }

  if (!variantId) {
    throw Error('Variant ID not defined')
  }

  const { queryStates, anyLoading } = useQuery<Data>({
    dbName: pouchDbName,
    queries: [
      {
        // Significant-only (fast) rows, filtered server-side to the active ancestry/sequencing type
        url: buildFastPhewasUrl(axaouDevUrl, variantId, ancestryGroup, sequencingType),
        name: 'variantAssociations',
      },
      {
        url: `${axaouDevUrl}/variants/annotations/${variantId}?extended=true`,
        name: 'variantAnnotations',
      },
      { url: `${axaouDevUrl}/analyses?ancestry_group=${ancestryGroup}`, name: 'analysesMetadata' },
      { url: `${axaouDevUrl}/categories`, name: 'categories' },
    ],
    deps: [variantId, ancestryGroup, sequencingType],
    cacheEnabled,
  })

  // Stage 2: every tested phenotype (slow Hail path). Separate from useQuery so it
  // never blocks the significant rows; keyed per request so rows never cross variants.
  const fullPhewas = useFullVariantPhewas(variantId, ancestryGroup, sequencingType)
  const fullStage: FullPhewasStage = !fullPhewas.supported
    ? 'unsupported'
    : fullPhewas.status === 'success'
      ? 'full'
      : fullPhewas.status === 'error'
        ? 'partial-error'
        : 'partial-loading'

  const fastRows = queryStates.variantAssociations?.data
  const metadataRows = queryStates.analysesMetadata?.data
  const fullRows = fullPhewas.rows
  const phewasRows = React.useMemo(() => {
    if (!fastRows || !metadataRows) return null
    const merged = mergeVariantPhewasRows(
      fastRows as unknown as VariantPhewasApiRow[],
      fullRows
    )
    // Only plottable rows (finite p) are listed, so counts match what is shown.
    const rows = joinVariantPhewasWithMetadata(merged.rows, metadataRows).filter(
      (row) => typeof row.pvalue === 'number' && !Number.isNaN(row.pvalue)
    )
    return {
      rows,
      significantCount: rows.filter((row) => row.isSignificant).length,
      testedCount: rows.length,
      hasFull: merged.hasFull,
    }
  }, [fastRows, metadataRows, fullRows])

  if (anyLoading()) {
    return (
      <Container>
        <Spinner />
      </Container>
    )
  }

  if (queryStates.variantAssociations.error) {
    const variantPhewasError = queryStates.variantAssociations.error
    if (
      variantPhewasError.status == 404 &&
      variantPhewasError.response &&
      variantPhewasError.response.detail
    ) {
      const detailMatch = variantPhewasError.response.detail.match(/ancestries: \[(.*?)\]/)
      const ancestries: AncestryGroupCodes[] = detailMatch
        ? detailMatch[1].split(', ').map((a: string) => a.replace(/'/g, ''))
        : []

      return (
        <Container>
          <StatusMessage>
            <strong>{variantId}</strong> not found in ancestry group:{' '}
            <strong>{ancestryGroup.toUpperCase()}</strong>
          </StatusMessage>
          {ancestries.length > 0 && (
            <div>
              <strong>Select an ancestry group where this variant is found:</strong>
              {ancestries.map((ancestry) => (
                <Button key={ancestry} onClick={() => setAncestryGroup(ancestry)}>
                  {ancestry.toUpperCase()}
                </Button>
              ))}
            </div>
          )}
        </Container>
      )
    }
    return (
      <Container>
        <StatusMessage>An error has occurred {variantPhewasError.message}</StatusMessage>
      </Container>
    )
  }

  const { variantAnnotations, variantAssociations, analysesMetadata, categories } = queryStates

  if (
    !variantAnnotations.data ||
    !variantAssociations.data ||
    !analysesMetadata.data ||
    !categories.data
  ) {
    return (
      <Container>
        <StatusMessage>No Data Found</StatusMessage>
      </Container>
    )
  }

  const rawAnnotation = queryStates.variantAnnotations?.data;
  const annotationArray = Array.isArray(rawAnnotation) ? rawAnnotation : (rawAnnotation ? [rawAnnotation] : []);
  const variantAnnotationsWithId = addVariantIdsToList(annotationArray);

  let variantData = variantAnnotationsWithId[0]

  if (!variantData) return <p>lksjdf</p>

  variantData = annotateWorstConsequence(variantData)

  const uniquePhenotypes = phewasRows ? phewasRows.rows : []

  const categoriesPrepared = categories.data.map(modifyCategoryColor)

  const [chrom, pos, ref, alt] = variantData.variant_id.split('-')

  const start = Number(pos) - 300000
  const stop = Number(pos) + 300000

  const mediumBreakpointMinWidth = 500
  const mediumBreakpoint = showPhewasControls
    ? mediumBreakpointMinWidth + 350
    : mediumBreakpointMinWidth

  const baseColumns = [
    'description_with_link',
    'info',
    'pval_variant',
    'select',
    'show_phewas_variant_exome',
  ]

  const mediumColumns =
    // resultLayout === 'full-phewas' || resultLayout === 'expanded-phewas'
    size.width > mediumBreakpoint ? ['BETA', 'n_cases', 'n_controls'] : []

  const wideColumns = resultLayout === 'full' ? ['phenotype', 'trait_type', 'sex', 'category'] : []

  const columns = [...baseColumns, ...mediumColumns, ...wideColumns]

  const phenotypesInVariantColumns = getPhenotypeColumns({
    columns,
    gene: { gene: { gene_id: variantData.gene_id } },
    region: { chrom, start, stop, ref, alt },
    variantId,
    width,
    history,
    selectedAnalyses: analyses,
    toggleSelectedAnalysis,
    analysesColors,
    showSelectAnalysesOnly,
  })
  const onPointClick = (phenotype: any) => {
    goToAssociation(phenotype.analysis_id, {
      variantId,
      geneId: variantData.gene_id,
      regionId: null,
    })
  }

  const onHoverAnalysis = (analysisId: string) => {
    setHoveredAnalysis(analysisId)
    setHoveredVariant(variantId)
  }

  const hasUnfilteredAssociations = shouldRenderVariantPhewas(uniquePhenotypes.length)
  const isFullStage = fullStage === 'full'
  const countText = formatVariantPhewasCount({
    // Before the full rows arrive every listed row is a significant (fast) hit.
    significantCount: isFullStage ? phewasRows?.significantCount ?? 0 : uniquePhenotypes.length,
    testedCount: uniquePhenotypes.length,
    hasFull: isFullStage,
  })
  const fullPhewasStatus = (
    <FullPhewasStatus
      stage={fullStage}
      isTimeout={fullPhewas.isTimeout}
      onRetry={fullPhewas.retry}
    />
  )
  const associationCount = (
    <>
      {countText} with <strong>{variantData.variant_id}</strong>
      {fullPhewasStatus}
    </>
  )

  return (
    <Container data-variant-phewas-layout={layout}>
      <DocumentTitle title={variantId} />
      {layout === 'composed' ? (
        <VariantWorkspaceTitle id="focused-variant-title">
          Variant: {variantId}
        </VariantWorkspaceTitle>
      ) : (
        <h3>Variant: {variantId}</h3>
      )}
      <VariantInfo variantData={variantData} />

      <VariantAssociationsSection
        aria-labelledby={layout === 'composed' ? 'variant-associations-heading' : undefined}
        data-focused-variant-section="associations"
      >
        {layout === 'composed' ? (
          <>
            <h2 id="variant-associations-heading">Variant associations</h2>
            {hasUnfilteredAssociations && (
              <VariantAssociationCount>{associationCount}</VariantAssociationCount>
            )}
          </>
        ) : (
          <h3 className="app-section-title variant-phewas">
            {hasUnfilteredAssociations ? associationCount : 'Variant associations'}
          </h3>
        )}
        {hasUnfilteredAssociations ? (
          <PhewasStageContainer data-phewas-stage={fullStage}>
            <Phewas
              uniquePhenotypes={uniquePhenotypes}
              categories={categoriesPrepared}
              burdenSet={burdenSet}
              setBurdenSet={setBurdenSet}
              availableAncestries={[]}
              columns={phenotypesInVariantColumns}
              onPointClick={onPointClick}
              onHoverAnalysis={onHoverAnalysis}
              exportFileName={`variant-phewas-exomes_${variantId}`}
              phewasType="variant"
              layoutMode={getVariantPhewasLayoutMode(layout)}
              size={size}
              emphasizePoint={isFullStage ? isSignificantRow : undefined}
              lowQualityPoint={isLowQualityPhenotype}
              pointNote={lowQualityPointNote}
            />
          </PhewasStageContainer>
        ) : (
          <EmptyAssociationsCallout role="status">
            {VARIANT_ASSOCIATION_EMPTY_MESSAGE}
            {!isFullStage && fullPhewasStatus}
          </EmptyAssociationsCallout>
        )}
      </VariantAssociationsSection>
      {/* {warnings} */}
    </Container>
  )
}
export default withSize()(ConnectedVariantPhewas) as React.FC<VariantPhewasProps>
