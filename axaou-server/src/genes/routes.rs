//! Gene route handlers
//!
//! Provides endpoints for cross-phenotype gene queries backed by ClickHouse.

use crate::api::AppState;
use crate::clickhouse::models::{GeneAssociationRow, GeneSummaryRow};
use crate::error::AppError;
use crate::models::GeneAssociationApi;
use crate::response::{LookupResult, QueryTimer};
use axum::{
    extract::{Path, Query, State},
    Json,
};
use clickhouse::Row;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Query parameters for gene PheWAS endpoint
#[derive(Debug, Deserialize)]
pub struct GeneQuery {
    /// Ancestry group filter (default: "meta")
    pub ancestry: Option<String>,
    /// Annotation type filter (e.g., "pLoF", "missenseLC")
    pub annotation: Option<String>,
    /// Query mode (fast/slow) - accepted but currently ignored
    #[serde(default)]
    pub query_mode: Option<String>,
}

/// GET /api/genes/phewas/:gene_id
///
/// Returns gene association results across all phenotypes for a specific gene.
/// This is the gene-level PheWAS endpoint.
///
/// The gene_id can be either an Ensembl ID (ENSG...) or a gene symbol.
pub async fn get_gene_phewas(
    State(state): State<Arc<AppState>>,
    Path(gene_id): Path<String>,
    Query(params): Query<GeneQuery>,
) -> Result<Json<LookupResult<GeneAssociationApi>>, AppError> {
    let timer = QueryTimer::start();
    let ancestry = params.ancestry.unwrap_or_else(|| "meta".to_string());

    // Resolve gene symbol to ENSG ID via gene_models for fast index lookup
    let resolved_gene_id = if gene_id.starts_with("ENSG") {
        gene_id.clone()
    } else {
        // Look up ENSG ID from symbol
        #[derive(clickhouse::Row, Deserialize)]
        struct GeneIdRow { gene_id: String }
        let row: Option<GeneIdRow> = state
            .clickhouse
            .query("SELECT gene_id FROM gene_models WHERE symbol = ? LIMIT 1")
            .bind(&gene_id)
            .fetch_optional()
            .await
            .ok()
            .flatten();
        row.map(|r| r.gene_id).unwrap_or_else(|| gene_id.clone())
    };

    let (where_clause, search_value) = if resolved_gene_id.starts_with("ENSG") {
        ("gene_id = ?", resolved_gene_id)
    } else {
        ("gene_symbol = ?", gene_id.clone())
    };

    // Use gene_associations_by_gene (sorted by gene_id, no per-phenotype partitioning)
    // for fast gene lookups instead of gene_associations (partitioned by phenotype).
    let base_query = format!(
        r#"
        SELECT gene_id, gene_symbol, annotation, max_maf, phenotype, ancestry,
               pvalue, pvalue_burden, pvalue_skat, beta_burden, mac,
               mac_case, mac_control, contig, gene_start_position, xpos
        FROM gene_associations_by_gene
        WHERE {} AND ancestry = ?
        {}
        ORDER BY pvalue ASC
        "#,
        where_clause,
        if params.annotation.is_some() {
            "AND annotation = ?"
        } else {
            ""
        }
    );

    let mut query = state.clickhouse.query(&base_query);
    query = query.bind(&search_value).bind(&ancestry);

    if let Some(ref annotation) = params.annotation {
        query = query.bind(annotation);
    }

    let rows = query
        .fetch_all::<GeneAssociationRow>()
        .await
        .map_err(|e| AppError::DataTransformError(format!("ClickHouse query error: {}", e)))?;

    let api_rows: Vec<GeneAssociationApi> = rows.into_iter().map(|r| r.to_api()).collect();
    Ok(Json(LookupResult::new(api_rows, timer.elapsed())))
}

/// Query parameters for top gene associations endpoint
#[derive(Debug, Deserialize)]
pub struct TopGenesQuery {
    /// Ancestry group filter (required)
    pub ancestry: String,
    /// Annotation type filter (e.g., "pLoF")
    pub annotation: Option<String>,
    /// Maximum number of results (default: 100)
    pub limit: Option<u64>,
    /// Minimum p-value threshold (default: 0)
    pub min_p: Option<f64>,
    /// Maximum p-value threshold (default: 1e-6)
    pub max_p: Option<f64>,
    /// Query mode (fast/slow) - accepted but currently ignored
    #[serde(default)]
    pub query_mode: Option<String>,
}

/// GET /api/genes/top-associations
///
/// Returns the most significant gene-phenotype associations globally.
/// Results are ordered by p-value ascending.
pub async fn get_top_associations(
    State(state): State<Arc<AppState>>,
    Query(params): Query<TopGenesQuery>,
) -> Result<axum::response::Response, AppError> {
    let timer = QueryTimer::start();
    let limit = params.limit.unwrap_or(100000);
    let min_p = params.min_p.unwrap_or(0.0);
    let max_p = params.max_p.unwrap_or(1e-4);

    let dv = state.data_version.as_deref().unwrap_or("none");
    let cache_key = format!(
        "top_genes_v2:{}:{}:{}:{}:{}",
        params.ancestry,
        params.annotation.as_deref().unwrap_or("none"),
        min_p,
        max_p,
        dv
    );

    if let Some(cached_bytes) = state.api_cache.get(&cache_key).await {
        return Ok(axum::response::Response::builder()
            .status(axum::http::StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(cached_bytes))
            .unwrap());
    }

    let base_query = format!(
        r#"
        SELECT gene_id, gene_symbol, annotation, max_maf, phenotype, ancestry,
               pvalue, pvalue_burden, pvalue_skat, beta_burden, mac,
               mac_case, mac_control, contig, gene_start_position, xpos
        FROM gene_associations
        WHERE ancestry = ?
          AND pvalue IS NOT NULL
          AND pvalue >= ?
          AND pvalue <= ?
          {}
        ORDER BY pvalue ASC
        LIMIT ?
        "#,
        if params.annotation.is_some() {
            "AND annotation = ?"
        } else {
            ""
        }
    );

    let mut query = state.clickhouse.query(&base_query);
    query = query.bind(&params.ancestry).bind(min_p).bind(max_p);

    if let Some(ref annotation) = params.annotation {
        query = query.bind(annotation);
    }

    query = query.bind(limit);

    let rows = query
        .fetch_all::<GeneAssociationRow>()
        .await
        .map_err(|e| AppError::DataTransformError(format!("ClickHouse query error: {}", e)))?;

    let api_rows: Vec<GeneAssociationApi> = rows.into_iter().map(|r| r.to_api()).collect();
    let result = LookupResult::new(api_rows, timer.elapsed());
    let json_bytes =
        serde_json::to_vec(&result).map_err(|e| AppError::DataTransformError(e.to_string()))?;

    state
        .api_cache
        .insert(cache_key, json_bytes.clone())
        .await;

    Ok(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(json_bytes))
        .unwrap())
}

/// Response type for gene symbol list with IDs
#[derive(Debug, Clone, Serialize, Deserialize, Row)]
pub struct GeneSymbolRow {
    pub gene_symbol: String,
    pub gene_id: String,
}

/// `api_cache` key for the serialized `/genes/all-symbols` response.
pub fn all_symbols_cache_key(state: &AppState) -> String {
    let dv = state.data_version.as_deref().unwrap_or("none");
    format!("gene_symbols_all_{}", dv)
}

/// Run the all-symbols query (a full GROUP BY over `gene_associations`, ~5-6 s)
/// and store the serialized JSON array in `api_cache`. Shared by the handler and
/// startup cache warming.
pub async fn load_all_symbols_json(state: &AppState) -> Result<Vec<u8>, AppError> {
    let query = r#"
        SELECT gene_symbol, any(gene_id) as gene_id
        FROM gene_associations
        WHERE gene_symbol != ''
        GROUP BY gene_symbol
        ORDER BY gene_symbol
    "#;

    let rows = state
        .clickhouse
        .query(query)
        .fetch_all::<GeneSymbolRow>()
        .await
        .map_err(|e| AppError::DataTransformError(format!("ClickHouse query error: {}", e)))?;

    let json_bytes =
        serde_json::to_vec(&rows).map_err(|e| AppError::DataTransformError(e.to_string()))?;
    state
        .api_cache
        .insert(all_symbols_cache_key(state), json_bytes.clone())
        .await;
    Ok(json_bytes)
}

/// GET /api/genes/all-symbols
///
/// Returns distinct gene symbols with their IDs for autocomplete functionality.
/// Results are ordered alphabetically by gene symbol. The response (a bare JSON
/// array) is cached in `api_cache` and warmed at startup.
pub async fn get_all_symbols(
    State(state): State<Arc<AppState>>,
) -> Result<axum::response::Response, AppError> {
    let json_bytes = match state.api_cache.get(&all_symbols_cache_key(&state)).await {
        Some(cached_bytes) => cached_bytes,
        None => load_all_symbols_json(&state).await?,
    };

    Ok(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(json_bytes))
        .unwrap())
}

/// Query parameters for specific gene associations via query string
#[derive(Debug, Deserialize)]
pub struct GeneAssociationsQueryParams {
    pub gene_id: String,
    pub analysis_id: String,
    pub ancestry_group: String,
    #[serde(default)]
    pub use_index: Option<String>,
}

/// GET /api/genes/associations
///
/// Returns gene associations for a specific gene, phenotype, and ancestry.
/// Maps to the frontend's specific query parameter format.
pub async fn get_genes_associations(
    State(state): State<Arc<AppState>>,
    Query(params): Query<GeneAssociationsQueryParams>,
) -> Result<Json<Vec<crate::models::GeneAssociationApi>>, AppError> {
    let base_query = r#"
        SELECT gene_id, gene_symbol, annotation, max_maf, phenotype, ancestry,
               pvalue, pvalue_burden, pvalue_skat, beta_burden, mac,
               mac_case, mac_control, contig, gene_start_position, xpos
        FROM gene_associations
        WHERE gene_id = ? AND phenotype = ? AND ancestry = ?
        ORDER BY pvalue ASC
    "#;

    let rows = state
        .clickhouse
        .query(base_query)
        .bind(&params.gene_id)
        .bind(&params.analysis_id)
        .bind(&params.ancestry_group)
        .fetch_all::<GeneAssociationRow>()
        .await
        .map_err(|e| AppError::DataTransformError(format!("ClickHouse query error: {}", e)))?;

    let api_rows: Vec<crate::models::GeneAssociationApi> =
        rows.into_iter().map(|r| r.to_api()).collect();
    Ok(Json(api_rows))
}

/// Query parameters for gene associations interval endpoint
#[derive(Debug, Deserialize)]
pub struct GeneIntervalQuery {
    /// Ancestry group filter (default: "meta")
    pub ancestry: Option<String>,
    /// Annotation type filter
    pub annotation: Option<String>,
    /// Analysis ID (phenotype) filter
    pub analysis_id: Option<String>,
    /// Maximum number of results (default: 1000)
    pub limit: Option<u64>,
    /// Query mode (fast/slow) - accepted but currently ignored
    #[serde(default)]
    pub query_mode: Option<String>,
}

/// GET /api/genes/associations/interval/:interval
///
/// Returns gene associations within a genomic interval.
/// Interval format: "chr1:12345-67890"
pub async fn get_genes_in_interval(
    State(state): State<Arc<AppState>>,
    Path(interval): Path<String>,
    Query(params): Query<GeneIntervalQuery>,
) -> Result<Json<LookupResult<GeneAssociationApi>>, AppError> {
    use crate::clickhouse::xpos::parse_interval_to_xpos;

    let timer = QueryTimer::start();
    let (xpos_start, xpos_end) = parse_interval_to_xpos(&interval)?;
    let ancestry = params.ancestry.unwrap_or_else(|| "meta".to_string());
    let limit = params.limit.unwrap_or(1000);

    let mut filters = String::new();
    if params.analysis_id.is_some() {
        filters.push_str("AND phenotype = ? ");
    }
    if params.annotation.is_some() {
        filters.push_str("AND annotation = ? ");
    }

    let base_query = format!(
        r#"
        SELECT gene_id, gene_symbol, annotation, max_maf, phenotype, ancestry,
               pvalue, pvalue_burden, pvalue_skat, beta_burden, mac,
               mac_case, mac_control, contig, gene_start_position, xpos
        FROM gene_associations
        WHERE ancestry = ?
          AND xpos >= ?
          AND xpos <= ?
          {filters}
        ORDER BY pvalue ASC
        LIMIT ?
        "#,
    );

    let mut query = state.clickhouse.query(&base_query);
    query = query.bind(&ancestry).bind(xpos_start).bind(xpos_end);

    if let Some(ref analysis_id) = params.analysis_id {
        query = query.bind(analysis_id);
    }
    if let Some(ref annotation) = params.annotation {
        query = query.bind(annotation);
    }

    query = query.bind(limit);

    let rows = query
        .fetch_all::<GeneAssociationRow>()
        .await
        .map_err(|e| AppError::DataTransformError(format!("ClickHouse query error: {}", e)))?;

    let api_rows: Vec<GeneAssociationApi> = rows.into_iter().map(|r| r.to_api()).collect();
    Ok(Json(LookupResult::new(api_rows, timer.elapsed())))
}

/// GET /api/genes/summary
///
/// Returns all rows from the gene_summary derived table,
/// ordered by significant phenotype count descending.
pub async fn get_genes_summary(
    State(state): State<Arc<AppState>>,
) -> Result<axum::response::Response, AppError> {
    let timer = QueryTimer::start();

    let dv = state.data_version.as_deref().unwrap_or("none");
    let cache_key = format!("genes_summary_all_{}", dv);

    if let Some(cached_bytes) = state.api_cache.get(&cache_key).await {
        return Ok(axum::response::Response::builder()
            .status(axum::http::StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(cached_bytes))
            .unwrap());
    }

    let query =
        "SELECT * FROM gene_summary ORDER BY sig_phenos_variant_count DESC, gene_symbol ASC";

    let rows = state
        .clickhouse
        .query(query)
        .fetch_all::<GeneSummaryRow>()
        .await
        .map_err(|e| AppError::DataTransformError(format!("ClickHouse query error: {}", e)))?;

    let result = LookupResult::new(rows, timer.elapsed());
    let json_bytes =
        serde_json::to_vec(&result).map_err(|e| AppError::DataTransformError(e.to_string()))?;

    state
        .api_cache
        .insert(cache_key, json_bytes.clone())
        .await;

    Ok(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(json_bytes))
        .unwrap())
}
