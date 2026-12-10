//! API route handlers for the AxAoU server

use crate::error::AppError;
use crate::gene_queries::GeneQueryEngine;
use crate::models::{
    AnalysisAsset, AnalysisAssets, AnalysisDetail, AnalysisMetadata, AncestryGroup,
    GeneAssociationResponse, GeneModel, GeneQueryParams, LoadedAnalysis,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Application state shared across all handlers
pub struct AppState {
    /// Cached analysis metadata (lazy-loaded in background after startup)
    pub metadata: Arc<RwLock<Vec<AnalysisMetadata>>>,
    /// Discovered analysis assets (lazily loaded)
    pub assets: Arc<RwLock<Option<AnalysisAssets>>>,
    /// On-demand gene association query engine
    pub gene_queries: GeneQueryEngine,
    /// ClickHouse client for variant queries
    pub clickhouse: clickhouse::Client,
    /// Hail Table client for slow-path queries (directly from GCS)
    pub hail_client: genohype_core::genomic::HailClient,
    /// In-memory cache for Manhattan plot data, images, and API JSON responses
    pub api_cache: moka::future::Cache<String, Vec<u8>>,
    /// Current data version string extracted from config
    pub data_version: Option<String>,
    /// Full variant PheWAS from the variant-major Hail MatrixTables
    pub mt_phewas: Arc<crate::variants::mt_phewas::MtPhewasService>,
}

/// Query parameters for the /api/analyses endpoint
#[derive(Debug, Deserialize)]
pub struct AnalysisQuery {
    /// Filter by ancestry group (case-insensitive)
    /// e.g., "meta", "EUR", "AFR", etc.
    pub ancestry_group: Option<String>,
}

/// Handler for GET /api/analyses
///
/// Returns all analysis metadata, optionally filtered by ancestry_group.
/// The frontend typically requests `?ancestry_group=meta` to get meta-analysis results.
pub async fn get_analyses(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AnalysisQuery>,
) -> (StatusCode, Json<Vec<AnalysisMetadata>>) {
    let metadata = state.metadata.read().await;
    let filtered_data: Vec<AnalysisMetadata> = if let Some(ref ancestry) = params.ancestry_group {
        metadata
            .iter()
            .filter(|m| m.ancestry_group.eq_ignore_ascii_case(ancestry))
            .cloned()
            .collect()
    } else {
        metadata.clone()
    };

    (StatusCode::OK, Json(filtered_data))
}

/// Application configuration returned to the frontend
#[derive(Debug, Clone, serde::Serialize)]
pub struct AxaouConfig {
    pub ancestry_codes: Vec<String>,
    pub burden_sets: Vec<String>,
    pub burden_pvalue_fields: Vec<String>,
    pub default_max_maf: String,
    pub reference_genome: String,
    pub test_analyses: Vec<String>,
    pub test_ancestry_codes: Vec<String>,
    pub test_gene_symbols: Vec<String>,
    pub test_intervals: Vec<String>,
    pub variant_pvalue_threshold: f64,
    pub top_gene_associations_threshold: f64,
    pub data_version: Option<String>,
}

/// Extract the data version (timestamp) from the output_dir in phenotype-data.toml
pub fn extract_data_version() -> Option<String> {
    use serde::Deserialize;
    use std::path::Path;

    #[derive(Deserialize)]
    struct TomlConfig {
        job: JobConfig,
    }

    #[derive(Deserialize)]
    struct JobConfig {
        output_dir: String,
    }

    // Try to read the phenotype-data.toml file
    let config_path = Path::new("phenotype-data.toml");
    if !config_path.exists() {
        tracing::warn!("phenotype-data.toml not found, data_version will be None");
        return None;
    }

    let contents = match std::fs::read_to_string(config_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("Failed to read phenotype-data.toml: {}", e);
            return None;
        }
    };

    let config: TomlConfig = match toml::from_str(&contents) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("Failed to parse phenotype-data.toml: {}", e);
            return None;
        }
    };

    // Extract the final path segment (e.g., "20260202-0942" from "gs://axaou-central/browserv2/analyses/20260202-0942")
    let version = config
        .job
        .output_dir
        .split('/')
        .last()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    if let Some(ref v) = version {
        tracing::info!("Extracted data version: {}", v);
    } else {
        tracing::warn!("Could not extract data version from output_dir");
    }

    version
}

/// Handler for GET /api/config
///
/// Returns static application configuration for the frontend.
pub async fn get_config() -> Json<AxaouConfig> {
    Json(AxaouConfig {
        ancestry_codes: vec![
            "afr".to_string(),
            "amr".to_string(),
            "eas".to_string(),
            "eur".to_string(),
            "mid".to_string(),
            "sas".to_string(),
            "meta".to_string(),
        ],
        burden_sets: vec![
            "pLoF".to_string(),
            "missenseLC".to_string(),
            "synonymous".to_string(),
        ],
        burden_pvalue_fields: vec![
            "pvalue".to_string(),
            "pvalue_burden".to_string(),
            "pvalue_skat".to_string(),
        ],
        default_max_maf: "0.001".to_string(),
        reference_genome: "GRCh38".to_string(),
        test_analyses: vec!["height".to_string()],
        test_ancestry_codes: vec!["eur".to_string(), "meta".to_string()],
        test_gene_symbols: vec![
            "FGFR2".to_string(),
            "GDF5".to_string(),
            "SHOX".to_string(),
        ],
        test_intervals: vec![
            "chr10:121478332-121598458".to_string(),
            "chr20:35433347-35454746".to_string(),
            "chrX:624344-659411".to_string(),
        ],
        variant_pvalue_threshold: 1.0,
        top_gene_associations_threshold: 1e-6,
        data_version: extract_data_version(),
    })
}

/// Category summary derived from analysis metadata
#[derive(Debug, Clone, serde::Serialize)]
pub struct AnalysisCategory {
    pub category: String,
    pub color: String,
    pub analyses: Vec<String>,
    #[serde(rename = "analysisCount")]
    pub analysis_count: usize,
    pub phenocodes: Vec<String>,
    #[serde(rename = "phenoCount")]
    pub pheno_count: usize,
}

/// Tableau 20 palette — the industry standard for categorical data visualization.
/// 10 pairs of base + lighter shade, designed for maximum perceptual distinctness.
const TABLEAU_20: &[&str] = &[
    "#4e79a7", // blue
    "#f28e2b", // orange
    "#e15759", // red
    "#76b7b2", // teal
    "#59a14f", // green
    "#edc948", // yellow
    "#b07aa1", // purple
    "#ff9da7", // pink
    "#9c755f", // brown
    "#bab0ac", // grey
    "#a0cbe8", // light blue
    "#ffbe7d", // light orange
    "#ff9888", // light red
    "#8cd17d", // light green
    "#b6992d", // dark yellow
    "#d4a6c8", // light purple
    "#86bcb6", // light teal
    "#fabfd2", // light pink
    "#d7b5a6", // light brown
    "#79706e", // dark grey
];


/// Handler for GET /api/categories
///
/// Returns category summaries derived from analysis metadata.
/// Each category includes the list of analyses and counts.
pub async fn get_categories(
    State(state): State<Arc<AppState>>,
) -> Json<Vec<AnalysisCategory>> {
    use std::collections::HashMap;

    // Group analyses by category
    let mut by_category: HashMap<String, Vec<String>> = HashMap::new();
    let metadata = state.metadata.read().await;

    for meta in metadata.iter() {
        by_category
            .entry(meta.category.clone())
            .or_default()
            .push(meta.analysis_id.clone());
    }

    // Build category summaries
    let mut categories: Vec<AnalysisCategory> = by_category
        .into_iter()
        .map(|(category, mut analyses)| {
            analyses.sort();
            analyses.dedup();
            let count = analyses.len();
            AnalysisCategory {
                color: String::new(), // assigned below after sorting
                phenocodes: analyses.clone(),
                pheno_count: count,
                analyses,
                analysis_count: count,
                category,
            }
        })
        .collect();

    // Sort by category name, then assign colors sequentially for guaranteed uniqueness
    categories.sort_by(|a, b| a.category.cmp(&b.category));
    for (i, cat) in categories.iter_mut().enumerate() {
        cat.color = TABLEAU_20[i % TABLEAU_20.len()].to_string();
    }

    Json(categories)
}

/// Handler for GET /api/analyses/:analysis_id
///
/// Returns a single analysis metadata record by its ID (wrapped in array for frontend compatibility).
/// Filters by ancestry_group query parameter; defaults to "meta" if not provided.
pub async fn get_analysis_by_id(
    State(state): State<Arc<AppState>>,
    Path(analysis_id): Path<String>,
    Query(params): Query<AnalysisQuery>,
) -> Result<Json<Vec<AnalysisMetadata>>, AppError> {
    let ancestry = params.ancestry_group.as_deref().unwrap_or("meta");
    let metadata = state.metadata.read().await;
    metadata
        .iter()
        .find(|m| {
            m.analysis_id.eq_ignore_ascii_case(&analysis_id)
                && m.ancestry_group.eq_ignore_ascii_case(ancestry)
        })
        .cloned()
        .map(|m| Json(vec![m]))
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "Analysis '{}' with ancestry '{}' not found",
                analysis_id, ancestry
            ))
        })
}

// ============================================================================
// Gene Model Endpoints
// ============================================================================

/// Handler for GET /api/genes/model/{gene_id}
///
/// Returns the gene model for a specific gene ID (e.g., "ENSG00000139618").
pub async fn get_gene_model(
    State(state): State<Arc<AppState>>,
    Path(gene_id): Path<String>,
) -> Result<Json<Vec<GeneModel>>, AppError> {
    // Use ClickHouse for fast queries
    let gene_models = crate::gene_models::GeneModelsClickHouse::new(state.clickhouse.clone());

    match gene_models.get_by_gene_id(&gene_id).await? {
        Some(model) => Ok(Json(vec![model])),
        None => Err(AppError::NotFound(format!("Gene not found"))),
    }
}

/// Handler for GET /api/genes/model/interval/{interval}
///
/// Returns all gene models within a genomic interval.
/// Interval format: "chr1:12345-67890" or "1:12345-67890"
pub async fn get_gene_models_in_interval(
    State(state): State<Arc<AppState>>,
    Path(interval): Path<String>,
) -> Result<Json<Vec<GeneModel>>, AppError> {
    // Use ClickHouse for fast queries
    let gene_models = crate::gene_models::GeneModelsClickHouse::new(state.clickhouse.clone());

    let genes = gene_models.get_in_interval(&interval).await?;
    Ok(Json(genes))
}

// ============================================================================
// Analysis Assets Endpoints
// ============================================================================

/// Query parameters for the /api/assets endpoint
#[derive(Debug, Deserialize)]
pub struct AssetsQuery {
    /// Filter by ancestry group (e.g., "eur", "meta")
    pub ancestry: Option<String>,
    /// Filter by asset type (e.g., "variant", "gene")
    pub asset_type: Option<String>,
    /// Filter by sequencing type (e.g., "exomes", "genomes")
    pub sequencing_type: Option<String>,
    /// Filter by analysis ID (phenotype name)
    pub analysis_id: Option<String>,
    /// Force refresh of cached assets
    #[serde(default)]
    pub refresh: bool,
}

/// Handler for GET /api/assets
///
/// Returns discovered analysis assets (per-phenotype result files).
/// Assets are lazily discovered on first request and cached.
pub async fn get_assets(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AssetsQuery>,
) -> Result<Json<Vec<AnalysisAsset>>, AppError> {
    // Check if we need to discover assets
    let needs_discovery = {
        let assets = state.assets.read().await;
        assets.is_none() || params.refresh
    };

    if needs_discovery {
        // Perform discovery
        tracing::info!("Discovering analysis assets from GCS...");
        let discovery = crate::analysis_assets::AssetDiscovery::new()?;

        // Get valid phenotypes from metadata for filtering
        let metadata = state.metadata.read().await;
        let valid_phenotypes = crate::analysis_assets::get_valid_phenotypes(&metadata);

        let discovered = discovery.discover_all(Some(&valid_phenotypes)).await?;
        tracing::info!("Discovered {} assets", discovered.assets.len());

        // Cache the results
        let mut assets_lock = state.assets.write().await;
        *assets_lock = Some(discovered);
    }

    // Read from cache and filter
    let assets = state.assets.read().await;
    let assets_ref = assets.as_ref().unwrap();

    // Apply filters
    let filtered: Vec<AnalysisAsset> = assets_ref
        .assets
        .iter()
        .filter(|a| {
            // Filter by ancestry
            if let Some(ref anc) = params.ancestry {
                if !a.ancestry_group.to_string().eq_ignore_ascii_case(anc) {
                    return false;
                }
            }
            // Filter by asset type
            if let Some(ref at) = params.asset_type {
                let asset_type_str = format!("{:?}", a.asset_type).to_lowercase();
                if !asset_type_str.contains(&at.to_lowercase()) {
                    return false;
                }
            }
            // Filter by sequencing type
            if let Some(ref st) = params.sequencing_type {
                match &a.sequencing_type {
                    Some(seq) if seq.to_string().eq_ignore_ascii_case(st) => {}
                    None if st.is_empty() => {}
                    _ => return false,
                }
            }
            // Filter by analysis ID
            if let Some(ref aid) = params.analysis_id {
                if !a.analysis_id.eq_ignore_ascii_case(aid) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    Ok(Json(filtered))
}

/// Handler for GET /api/assets/summary
///
/// Returns a summary of available assets (counts by ancestry, type, etc.)
pub async fn get_assets_summary(
    State(state): State<Arc<AppState>>,
) -> Result<Json<AssetsSummary>, AppError> {
    // Ensure assets are loaded
    let needs_discovery = {
        let assets = state.assets.read().await;
        assets.is_none()
    };

    if needs_discovery {
        tracing::info!("Discovering analysis assets from GCS for summary...");
        let discovery = crate::analysis_assets::AssetDiscovery::new()?;
        let metadata = state.metadata.read().await;
        let valid_phenotypes = crate::analysis_assets::get_valid_phenotypes(&metadata);
        let discovered = discovery.discover_all(Some(&valid_phenotypes)).await?;

        let mut assets_lock = state.assets.write().await;
        *assets_lock = Some(discovered);
    }

    let assets = state.assets.read().await;
    let assets_ref = assets.as_ref().unwrap();

    // Calculate summary
    let mut summary = AssetsSummary::default();
    summary.total_assets = assets_ref.assets.len();

    for asset in &assets_ref.assets {
        // Count by ancestry
        *summary
            .by_ancestry
            .entry(asset.ancestry_group.to_string())
            .or_insert(0) += 1;

        // Count by asset type
        *summary
            .by_asset_type
            .entry(format!("{:?}", asset.asset_type).to_lowercase())
            .or_insert(0) += 1;

        // Count by sequencing type
        if let Some(ref st) = asset.sequencing_type {
            *summary
                .by_sequencing_type
                .entry(st.to_string())
                .or_insert(0) += 1;
        }

        // Collect unique analysis IDs
        summary.unique_analysis_ids.insert(asset.analysis_id.clone());
    }

    summary.total_phenotypes = summary.unique_analysis_ids.len();

    Ok(Json(summary))
}

/// Summary of discovered assets
#[derive(Debug, Default, serde::Serialize)]
pub struct AssetsSummary {
    pub total_assets: usize,
    pub total_phenotypes: usize,
    pub by_ancestry: std::collections::HashMap<String, usize>,
    pub by_asset_type: std::collections::HashMap<String, usize>,
    pub by_sequencing_type: std::collections::HashMap<String, usize>,
    #[serde(skip)]
    unique_analysis_ids: std::collections::HashSet<String>,
}

// ============================================================================
// Gene Association Query Endpoints
// ============================================================================

/// Query parameters for the gene association endpoints
#[derive(Debug, Deserialize)]
pub struct GeneAssocQuery {
    /// Filter by ancestry group (default: "meta")
    pub ancestry: Option<String>,
    /// Filter by annotation type (e.g., "pLoF", "missenseLC")
    pub annotation: Option<String>,
    /// Filter by max MAF (default: 0.001)
    pub max_maf: Option<f64>,
}

impl GeneAssocQuery {
    fn to_params(&self) -> GeneQueryParams {
        GeneQueryParams {
            ancestry: self
                .ancestry
                .as_ref()
                .and_then(|s| AncestryGroup::from_dir_name(s)),
            annotation: self.annotation.clone(),
            max_maf: self.max_maf,
        }
    }
}

/// Query parameters for listing all genes
#[derive(Debug, Deserialize)]
pub struct GeneListQuery {
    /// Filter by ancestry group (default: "meta")
    pub ancestry: Option<String>,
    /// Filter by annotation type
    pub annotation: Option<String>,
    /// Filter by max MAF (default: 0.001)
    pub max_maf: Option<f64>,
    /// Maximum number of results to return (default: 1000)
    pub limit: Option<usize>,
    /// Number of results to skip (default: 0)
    pub offset: Option<usize>,
}

impl GeneListQuery {
    fn to_params(&self) -> GeneQueryParams {
        GeneQueryParams {
            ancestry: self
                .ancestry
                .as_ref()
                .and_then(|s| AncestryGroup::from_dir_name(s)),
            annotation: self.annotation.clone(),
            max_maf: self.max_maf,
        }
    }
}

/// Handler for GET /api/phenotype/{analysis_id}/genes/{gene_id}
///
/// Returns gene association results for a specific gene within a phenotype.
/// The gene_id can be an Ensembl ID (e.g., "ENSG00000139618") or symbol (e.g., "BRCA2").
pub async fn get_gene_associations(
    State(state): State<Arc<AppState>>,
    Path((analysis_id, gene_id)): Path<(String, String)>,
    Query(params): Query<GeneAssocQuery>,
) -> Result<Json<GeneAssociationResponse>, AppError> {
    // Ensure assets are loaded
    ensure_assets_loaded(&state).await?;

    let response = state
        .gene_queries
        .query_gene(&analysis_id, &gene_id, params.to_params())
        .await?;

    Ok(Json(response))
}

/// Handler for GET /api/phenotype/{analysis_id}/genes
///
/// Returns all gene association results for a phenotype.
/// Uses ClickHouse for fast queries (milliseconds vs 30s with Hail Tables).
/// Useful for building gene-level Manhattan plots or tables.
pub async fn list_gene_associations(
    State(state): State<Arc<AppState>>,
    Path(analysis_id): Path<String>,
    Query(params): Query<GeneListQuery>,
) -> Result<Json<Vec<crate::models::GeneAssociationApi>>, AppError> {
    let ancestry = params.ancestry.clone().unwrap_or_else(|| "meta".to_string());
    // Default to 0.001 if no max_maf provided
    let max_maf = params.max_maf.unwrap_or(0.001);

    // Set a high limit so we get all points for the Manhattan plot instead of capping at 1000
    let limit = params.limit.unwrap_or(50000) as u64;

    // Build query with optional annotation filter
    let base_query = if params.annotation.is_some() {
        r#"
        SELECT gene_id, gene_symbol, annotation, max_maf, phenotype, ancestry,
               pvalue, pvalue_burden, pvalue_skat, beta_burden, mac,
               mac_case, mac_control, contig, gene_start_position, xpos
        FROM gene_associations
        WHERE phenotype = ? AND ancestry = ? AND max_maf = ? AND annotation = ?
        ORDER BY pvalue ASC
        LIMIT ?
        "#
    } else {
        r#"
        SELECT gene_id, gene_symbol, annotation, max_maf, phenotype, ancestry,
               pvalue, pvalue_burden, pvalue_skat, beta_burden, mac,
               mac_case, mac_control, contig, gene_start_position, xpos
        FROM gene_associations
        WHERE phenotype = ? AND ancestry = ? AND max_maf = ?
        ORDER BY pvalue ASC
        LIMIT ?
        "#
    };

    let rows = if let Some(ref annotation) = params.annotation {
        state
            .clickhouse
            .query(base_query)
            .bind(&analysis_id)
            .bind(&ancestry)
            .bind(max_maf)
            .bind(annotation)
            .bind(limit)
            .fetch_all::<crate::clickhouse::models::GeneAssociationRow>()
            .await
            .map_err(|e| AppError::DataTransformError(format!("ClickHouse query error: {}", e)))?
    } else {
        state
            .clickhouse
            .query(base_query)
            .bind(&analysis_id)
            .bind(&ancestry)
            .bind(max_maf)
            .bind(limit)
            .fetch_all::<crate::clickhouse::models::GeneAssociationRow>()
            .await
            .map_err(|e| AppError::DataTransformError(format!("ClickHouse query error: {}", e)))?
    };

    let api_rows: Vec<crate::models::GeneAssociationApi> =
        rows.into_iter().map(|r| r.to_api()).collect();
    Ok(Json(api_rows))
}

/// Handler for GET /api/analyses-loaded
///
/// Returns a list of analyses that have discovered result assets,
/// grouped by analysis_id with details on available sequencing and ancestry groups.
pub async fn get_analyses_loaded(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<LoadedAnalysis>>, AppError> {
    ensure_assets_loaded(&state).await?;

    let assets_lock = state.assets.read().await;
    let assets_ref = assets_lock.as_ref().unwrap();

    let mut grouped: std::collections::HashMap<String, std::collections::HashSet<(String, String)>> =
        std::collections::HashMap::new();

    for asset in &assets_ref.assets {
        let seq_type = asset
            .sequencing_type
            .map(|s| s.to_string())
            .unwrap_or_else(|| "exomes".to_string());
        let anc = asset.ancestry_group.to_string();
        grouped
            .entry(asset.analysis_id.clone())
            .or_default()
            .insert((seq_type, anc));
    }

    let mut loaded: Vec<LoadedAnalysis> = grouped
        .into_iter()
        .map(|(analysis_id, details_set)| {
            let details = details_set
                .into_iter()
                .map(|(sequencing_type, ancestry_group)| AnalysisDetail {
                    sequencing_type,
                    ancestry_group,
                })
                .collect();
            LoadedAnalysis {
                analysis_id,
                details,
            }
        })
        .collect();

    // Sort for deterministic output
    loaded.sort_by(|a, b| a.analysis_id.cmp(&b.analysis_id));

    Ok(Json(loaded))
}

/// Ensure assets are loaded (discover if needed)
/// Uses double-checked locking to avoid redundant GCS discovery.
async fn ensure_assets_loaded(state: &AppState) -> Result<(), AppError> {
    // Fast path: check with read lock
    {
        let assets = state.assets.read().await;
        if assets.is_some() {
            return Ok(());
        }
    }

    // Slow path: acquire write lock and check again (double-checked locking)
    let mut assets_lock = state.assets.write().await;
    if assets_lock.is_some() {
        // Another request already populated the cache
        return Ok(());
    }

    // We hold the write lock, so we're the only one doing discovery
    tracing::info!("Discovering analysis assets from GCS...");
    let discovery = crate::analysis_assets::AssetDiscovery::new()?;
    let metadata = state.metadata.read().await;
    let valid_phenotypes = crate::analysis_assets::get_valid_phenotypes(&metadata);
    drop(metadata); // release read lock before long discovery operation
    let discovered = discovery.discover_all(Some(&valid_phenotypes)).await?;
    tracing::info!("Discovered {} assets", discovered.assets.len());

    *assets_lock = Some(discovered);

    Ok(())
}
