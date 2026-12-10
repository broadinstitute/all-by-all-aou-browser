//! AxAoU Server - Rust backend for analysis metadata and gene models
//!
//! This server reads Hail Tables from GCS using hail-decoder and serves
//! them via an HTTP API.
//!
//! ## Commands
//!
//! - `serve` - Run the HTTP server
//! - `discover` - Discover analysis assets from GCS and save to JSON
//! - `analyze` - Analyze/summarize discovered assets

mod admin;
mod analysis_assets;
mod api;
mod cli;
mod clickhouse;
mod data;
mod error;
mod gene_models;
mod gene_queries;
mod genes;
mod loadtest;
mod mcp;
mod models;
mod phenotype;
mod phenotype_display_names;
mod response;
mod variants;

use api::AppState;
use axum::{routing::get, Router};
use clap::{Parser, Subcommand};
use models::AnalysisAssets;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::sync::RwLock;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{Any, CorsLayer};
use tracing::info;

#[derive(Parser)]
#[command(name = "axaou-server")]
#[command(about = "AxAoU Rust server for analysis metadata and gene models")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the HTTP server
    Serve {
        /// Port to listen on
        #[arg(short, long, default_value = "3001")]
        port: u16,

        /// Path to pre-computed assets JSON (optional, will discover on-demand if not provided)
        #[arg(long)]
        assets_file: Option<PathBuf>,
    },

    /// Discover analysis assets from GCS and save to JSON
    Discover {
        /// Output file path for the discovered assets JSON
        #[arg(short, long, default_value = "assets.json")]
        output: PathBuf,

        /// Filter by metadata (only discover assets for known phenotypes)
        #[arg(long, default_value = "true")]
        filter_by_metadata: bool,
    },

    /// Analyze/summarize discovered assets
    Analyze {
        /// Input file path for the assets JSON
        #[arg(short, long, default_value = "assets.json")]
        input: PathBuf,
    },

    /// Query analysis assets with filters (outputs JSON)
    QueryAssets {
        /// Input file path for the assets JSON
        #[arg(short, long, default_value = "assets.json")]
        input: PathBuf,

        /// Filter by ancestry (afr, amr, eas, eur, mid, sas, meta)
        #[arg(long)]
        ancestry: Option<String>,

        /// Filter by asset type (variant, gene, variant_exp_p, gene_exp_p)
        #[arg(long, name = "type")]
        asset_type: Option<String>,

        /// Filter by sequencing type (exomes, genomes)
        #[arg(long)]
        seq_type: Option<String>,

        /// Filter by analysis ID / phenotype name (case-insensitive, supports partial match)
        #[arg(long)]
        analysis_id: Option<String>,

        /// Output only URIs (one per line) instead of full JSON
        #[arg(long)]
        uris_only: bool,

        /// Output only analysis IDs (unique, one per line)
        #[arg(long)]
        ids_only: bool,

        /// Limit number of results
        #[arg(long)]
        limit: Option<usize>,

        /// Sample a fraction of results (0.0-1.0, e.g., 0.1 for 10%)
        #[arg(long)]
        sample: Option<f64>,
    },

    /// Load data into ClickHouse from Hail Tables
    Ingest {
        #[command(subcommand)]
        command: cli::IngestCommand,
    },

    /// Build derived/aggregate tables from existing ClickHouse data
    Derive {
        #[command(subcommand)]
        command: cli::DeriveCommand,
    },

    /// Run load tests against a running server instance
    LoadTest {
        /// Path to the loadtest TOML configuration file
        #[arg(long)]
        config: PathBuf,
    },

    /// Run the MCP (Model Context Protocol) server
    Mcp {
        #[command(subcommand)]
        command: McpCommands,
    },
}

#[derive(Subcommand)]
enum McpCommands {
    /// Run MCP server over stdio transport
    Stdio,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Increase file descriptor limit to avoid "Too many open files" errors
    // macOS defaults to 256 which is too low for concurrent GCS requests
    increase_fd_limit();

    // Initialize tracing subscriber for logging
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("axaou_server=info".parse()?)
                .add_directive("genohype_core=info".parse()?),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Serve { port, assets_file } => {
            run_server(port, assets_file).await?;
        }
        Commands::Discover {
            output,
            filter_by_metadata,
        } => {
            run_discover(output, filter_by_metadata).await?;
        }
        Commands::Analyze { input } => {
            run_analyze(input).await?;
        }
        Commands::QueryAssets {
            input,
            ancestry,
            asset_type,
            seq_type,
            analysis_id,
            uris_only,
            ids_only,
            limit,
            sample,
        } => {
            run_query_assets(
                input,
                ancestry,
                asset_type,
                seq_type,
                analysis_id,
                uris_only,
                ids_only,
                limit,
                sample,
            )
            .await?;
        }
        Commands::Ingest { command } => {
            cli::run_ingest(command).await?;
        }
        Commands::Derive { command } => {
            cli::run_derive(command).await?;
        }
        Commands::LoadTest { config } => {
            cli::run_loadtest(config).await?;
        }
        Commands::Mcp { command } => {
            run_mcp(&command).await?;
        }
    }

    Ok(())
}

/// Run the MCP server over stdio transport
async fn run_mcp(cmd: &McpCommands) -> anyhow::Result<()> {
    use rmcp::ServiceExt;

    let clickhouse_client = clickhouse::client::connect();
    let provider = std::sync::Arc::new(mcp::provider::AxaouMcpProvider::new(clickhouse_client));
    let api_client = mcp::server::AouApiClient::new();
    let server = mcp::server::AxaouMcpServer::new(provider, api_client);

    match cmd {
        McpCommands::Stdio => {
            let transport = rmcp::transport::io::stdio();
            let service = server.serve(transport).await?;
            service.waiting().await?;
        }
    }

    Ok(())
}

/// Simple health check endpoint for Cloud Run
async fn health_check() -> &'static str {
    "ok"
}

/// Run the HTTP server
async fn run_server(port: u16, assets_file: Option<PathBuf>) -> anyhow::Result<()> {
    info!("Starting AxAoU Server...");

    // Initialize ClickHouse client (connection is lazy — no network call here)
    let clickhouse_client = clickhouse::client::connect();

    // Metadata and assets start empty — loaded in background after server binds port.
    // This avoids blocking startup on ClickHouse/GCS network round-trips.
    let metadata: Arc<RwLock<Vec<models::AnalysisMetadata>>> =
        Arc::new(RwLock::new(Vec::new()));
    let assets = Arc::new(RwLock::new(None));

    // If assets file provided, load in background
    let assets_file_clone = assets_file.clone();
    let assets_clone = Arc::clone(&assets);
    tokio::spawn(async move {
        if let Some(path) = assets_file_clone {
            info!("Loading pre-computed assets from {:?}...", path);
            match tokio::fs::read_to_string(&path).await {
                Ok(contents) => match serde_json::from_str::<AnalysisAssets>(&contents) {
                    Ok(parsed) => {
                        info!("Loaded {} assets from file.", parsed.assets.len());
                        *assets_clone.write().await = Some(parsed);
                    }
                    Err(e) => tracing::error!("Failed to parse assets file: {}", e),
                },
                Err(e) => tracing::error!("Failed to read assets file: {}", e),
            }
        }
    });

    // Create gene query engine with access to assets
    let gene_queries = gene_queries::GeneQueryEngine::new(Arc::clone(&assets));

    // Create Hail client for slow-path queries (caches up to 50 open tables)
    let hail_client = genohype_core::genomic::HailClient::new(50);

    let data_version = api::extract_data_version();

    // Create in-memory cache for Manhattan plots and API responses (~500MB max)
    // weigher returns KB, so max_capacity is in KB units
    let api_cache = moka::future::Cache::builder()
        .max_capacity(500_000)
        .time_to_live(std::time::Duration::from_secs(24 * 60 * 60))
        .weigher(|_key, value: &Vec<u8>| -> u32 {
            // Estimate weight as byte size in KB (1KB = 1 unit)
            (value.len() / 1024).max(1) as u32
        })
        .build();

    // Full variant PheWAS (MatrixTable point lookups) with its own response cache.
    let mt_cfg = variants::mt_phewas::MtPhewasConfig::from_env();
    info!(
        "Full PheWAS MTs: base={} preload={:?} timeout={:?} cache={}MB",
        mt_cfg.results_base, mt_cfg.preload, mt_cfg.lookup_timeout, mt_cfg.cache_mb
    );
    let mt_phewas = Arc::new(variants::mt_phewas::MtPhewasService::new(
        mt_cfg,
        Arc::new(variants::mt_phewas::GenohypeMtLookup::new()),
    ));

    // Create shared application state
    let state = Arc::new(AppState {
        metadata: Arc::clone(&metadata),
        assets,
        gene_queries,
        clickhouse: clickhouse_client,
        hail_client,
        api_cache,
        data_version,
        mt_phewas: Arc::clone(&mt_phewas),
    });

    // Build the router with /api prefix to match proxy behavior
    let app = Router::new()
        .nest(
            "/api",
            Router::new()
                .route("/health", get(health_check))
                .route("/config", get(api::get_config))
                .route("/analyses", get(api::get_analyses))
                .route("/analyses/:analysis_id", get(api::get_analysis_by_id))
                .route("/categories", get(api::get_categories))
                .route("/genes/model/:gene_id", get(api::get_gene_model))
                .route(
                    "/genes/model/interval/:interval",
                    get(api::get_gene_models_in_interval),
                )
                // Analysis assets discovery endpoints
                .route("/analyses-loaded", get(api::get_analyses_loaded))
                .route("/assets", get(api::get_assets))
                .route("/assets/summary", get(api::get_assets_summary))
                // Gene association query endpoints
                .route(
                    "/phenotype/:analysis_id/genes",
                    get(api::list_gene_associations),
                )
                .route(
                    "/phenotype/:analysis_id/genes/:gene_id",
                    get(api::get_gene_associations),
                )
                // --- Phenotype / Gene Summary Routes (derived tables) ---
                .route(
                    "/phenotypes/summary",
                    get(phenotype::summary::get_phenotypes_summary),
                )
                .route(
                    "/genes/summary",
                    get(genes::routes::get_genes_summary),
                )
                // --- Phenotype / Manhattan Routes (ClickHouse-backed) ---
                .route(
                    "/phenotype/:analysis_id/loci",
                    get(phenotype::loci::get_phenotype_loci),
                )
                .route(
                    "/phenotype/:analysis_id/loci/:locus_id/variants",
                    get(phenotype::loci::get_locus_variants),
                )
                .route(
                    "/phenotype/:analysis_id/loci/:locus_id/plot",
                    get(phenotype::loci::get_locus_plot),
                )
                .route(
                    "/phenotype/:analysis_id/loci/:locus_id/plot/image",
                    get(phenotype::loci::get_locus_plot_image),
                )
                .route(
                    "/phenotype/:analysis_id/significant",
                    get(phenotype::significant::get_significant_variants),
                )
                .route(
                    "/phenotype/:analysis_id/plots",
                    get(phenotype::plots::get_phenotype_plots),
                )
                // --- Unified Overview Route ---
                .route(
                    "/phenotype/:analysis_id/overview",
                    get(phenotype::overview::get_phenotype_overview),
                )
                // --- Manhattan Plot Proxy Routes ---
                // --- Region Render Routes (server-side locus PNG) ---
                .route(
                    "/phenotype/:analysis_id/region/render",
                    get(phenotype::region_render::render_region_plot),
                )
                .route(
                    "/phenotype/:analysis_id/region/render/overlay",
                    get(phenotype::region_render::render_region_overlay),
                )
                // --- Manhattan Plot Proxy Routes ---
                .route(
                    "/phenotype/:analysis_id/manhattan",
                    get(phenotype::manhattan::get_manhattan_data),
                )
                .route(
                    "/phenotype/:analysis_id/manhattan/image",
                    get(phenotype::manhattan::get_manhattan_image),
                )
                .route(
                    "/phenotype/:analysis_id/manhattan/overlay",
                    get(phenotype::manhattan::get_manhattan_overlay),
                )
                // --- Variant Annotation Routes (ClickHouse-backed) ---
                .route(
                    "/variants/search",
                    get(variants::annotations::search_variants),
                )
                .route(
                    "/variants/annotations/:variant_id",
                    get(variants::annotations::get_annotation_by_id),
                )
                .route(
                    "/variants/annotations/interval/:interval",
                    get(variants::annotations::get_annotations_by_interval),
                )
                .route(
                    "/variants/annotations/gene/:gene_id",
                    get(variants::annotations::get_annotations_by_gene),
                )
                // --- Association / PheWAS Routes (ClickHouse-backed) ---
                .route(
                    "/variants/associations/variant/:variant_id",
                    get(variants::annotations::get_association_by_variant),
                )
                .route(
                    "/variants/associations/interval/:interval",
                    get(variants::annotations::get_associations_by_interval),
                )
                .route(
                    "/variants/associations/phewas/:variant_id",
                    get(variants::phewas::get_phewas_by_variant),
                )
                .route(
                    "/variants/associations/phewas/:variant_id/full",
                    get(variants::mt_phewas::get_phewas_full_by_variant),
                )
                .route(
                    "/variants/associations/phewas/interval/:interval",
                    get(variants::phewas::get_phewas_by_interval),
                )
                .route(
                    "/variants/associations/top",
                    get(variants::phewas::get_top_variants),
                )
                .route(
                    "/variants/associations/top-aggregated",
                    get(variants::phewas::get_top_variants_aggregated),
                )
                .route(
                    "/variants/associations/gene/:gene_id",
                    get(variants::associations::get_variants_by_gene),
                )
                .route(
                    "/variants/associations/manhattan/:analysis_id/top",
                    get(variants::associations::get_manhattan_top),
                )
                // --- Gene Routes (ClickHouse-backed) ---
                .route(
                    "/genes/phewas/:gene_id",
                    get(genes::routes::get_gene_phewas),
                )
                .route(
                    "/genes/top-associations",
                    get(genes::routes::get_top_associations),
                )
                .route(
                    "/genes/all-symbols",
                    get(genes::routes::get_all_symbols),
                )
                .route(
                    "/genes/associations",
                    get(genes::routes::get_genes_associations),
                )
                .route(
                    "/genes/associations/interval/:interval",
                    get(genes::routes::get_genes_in_interval),
                )
                // --- QQ Plot Route (ClickHouse-backed) ---
                .route(
                    "/phenotype/:analysis_id/qq",
                    get(phenotype::qq::get_qq_plot),
                )
                // --- Admin Routes ---
                .route(
                    "/admin/pipeline/stats",
                    get(admin::pipeline::get_pipeline_stats),
                )
                .route(
                    "/admin/cache/clear",
                    axum::routing::post(admin::pipeline::clear_cache),
                )
                ,
        )
        .layer(CompressionLayer::new())
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .with_state(state.clone());

    // Mount load test dashboard routes (optional — skipped on read-only filesystems like Cloud Run)
    let app = match loadtest::db::LoadTestDb::open("loadtest.db") {
        Ok(lt_db) => {
            let lt_state = Arc::new(loadtest::LoadTestState::new(lt_db));
            app.nest("/api/loadtest", loadtest::api::router(lt_state))
        }
        Err(e) => {
            tracing::warn!("Load test dashboard disabled: {}", e);
            app
        }
    };

    // Preload full-PheWAS MT metadata in the background (health stays instant)
    tokio::spawn(Arc::clone(&state.mt_phewas).preload_all());

    // Warm the cache in the background for the heaviest queries
    tokio::spawn(warm_cache(state));

    // Bind to configurable port
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!("Server listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

/// Pre-warm the API cache for the heaviest global queries.
/// Runs in the background so the server can start serving immediately.
async fn warm_cache(state: Arc<AppState>) {
    use crate::clickhouse::models::{
        AnalysisMetadataRow, GeneAssociationRow, GeneSummaryRow, PhenotypeSummaryRow,
    };
    use crate::response::{LookupResult, QueryTimer};

    // First: connect to ClickHouse and load metadata (needed before API can serve)
    match clickhouse::client::health_check(&state.clickhouse).await {
        Ok(_) => info!("Connected to ClickHouse"),
        Err(e) => tracing::warn!("ClickHouse connection warning: {}", e),
    }

    info!("Loading analysis metadata from ClickHouse...");
    match state
        .clickhouse
        .query("SELECT analysis_id, ancestry_group, category, description, description_more, trait_type, pheno_sex, n_cases, n_controls, lambda_gc_exome, lambda_gc_acaf, lambda_gc_gene_burden_001, keep_pheno_burden, keep_pheno_skat, keep_pheno_skato FROM analysis_metadata")
        .fetch_all::<AnalysisMetadataRow>()
        .await
    {
        Ok(rows) => {
            let api_rows: Vec<crate::models::AnalysisMetadata> =
                rows.iter().map(|r| r.to_api()).collect();
            info!("Loaded {} metadata records.", api_rows.len());
            *state.metadata.write().await = api_rows;
        }
        Err(e) => tracing::error!("Failed to load metadata: {}", e),
    }

    let dv = state.data_version.as_deref().unwrap_or("none");

    // 1. Phenotypes summary
    let timer = QueryTimer::start();
    match state
        .clickhouse
        .query("SELECT * FROM phenotype_summary ORDER BY sig_loci_count DESC, analysis_id ASC")
        .fetch_all::<PhenotypeSummaryRow>()
        .await
    {
        Ok(mut rows) => {
            for row in &mut rows {
                row.description = phenotype_display_names::apply_display_name(
                    &row.analysis_id,
                    &row.description,
                );
            }
            let key = format!("phenotypes_summary_all_{}", dv);
            if let Ok(bytes) = serde_json::to_vec(&LookupResult::new(rows, timer.elapsed())) {
                info!("Cache warm: phenotypes_summary ({} bytes)", bytes.len());
                state.api_cache.insert(key, bytes).await;
            }
        }
        Err(e) => tracing::warn!("Cache warm failed (phenotypes_summary): {}", e),
    }

    // 2. Genes summary
    let timer = QueryTimer::start();
    match state
        .clickhouse
        .query("SELECT * FROM gene_summary ORDER BY sig_phenos_variant_count DESC, gene_symbol ASC")
        .fetch_all::<GeneSummaryRow>()
        .await
    {
        Ok(rows) => {
            let key = format!("genes_summary_all_{}", dv);
            if let Ok(bytes) = serde_json::to_vec(&LookupResult::new(rows, timer.elapsed())) {
                info!("Cache warm: genes_summary ({} bytes)", bytes.len());
                state.api_cache.insert(key, bytes).await;
            }
        }
        Err(e) => tracing::warn!("Cache warm failed (genes_summary): {}", e),
    }

    // 2b. Gene symbols for search autocomplete (slow GROUP BY; the frontend
    // search box blocks first render on it)
    match genes::routes::load_all_symbols_json(&state).await {
        Ok(bytes) => info!("Cache warm: gene_symbols ({} bytes)", bytes.len()),
        Err(e) => tracing::warn!("Cache warm failed (gene_symbols): {}", e),
    }

    // 3. Top gene burden — warm the 3 annotation types for meta ancestry
    for annotation in &["pLoF", "missenseLC", "synonymous"] {
        let timer = QueryTimer::start();
        let query = r#"
            SELECT gene_id, gene_symbol, annotation, max_maf, phenotype, ancestry,
                   pvalue, pvalue_burden, pvalue_skat, beta_burden, mac,
                   mac_case, mac_control, contig, gene_start_position, xpos
            FROM gene_associations
            WHERE ancestry = 'meta'
              AND pvalue IS NOT NULL
              AND pvalue >= 0
              AND pvalue <= 0.0001
              AND annotation = ?
            ORDER BY pvalue ASC
            LIMIT 100000
        "#;
        match state
            .clickhouse
            .query(query)
            .bind(*annotation)
            .fetch_all::<GeneAssociationRow>()
            .await
        {
            Ok(rows) => {
                let api_rows: Vec<crate::models::GeneAssociationApi> =
                    rows.into_iter().map(|r| r.to_api()).collect();
                let key = format!("top_genes_v2:meta:{}:0:0.0001:{}", annotation, dv);
                if let Ok(bytes) =
                    serde_json::to_vec(&LookupResult::new(api_rows, timer.elapsed()))
                {
                    info!(
                        "Cache warm: top_genes/{} ({} bytes)",
                        annotation,
                        bytes.len()
                    );
                    state.api_cache.insert(key, bytes).await;
                }
            }
            Err(e) => tracing::warn!("Cache warm failed (top_genes/{}): {}", annotation, e),
        }
    }

    // 4. Top variants aggregated — warm default meta query
    let timer = QueryTimer::start();
    let query = r#"
        SELECT xpos, contig, position, ref, alt,
               top_pvalue, top_neg_log10_p, top_phenotype, num_associations,
               gene_id, gene_symbol, consequence,
               '' AS matched_phenotype, 0.0 AS matched_pvalue
        FROM top_variants_aggregated tva
        WHERE tva.ancestry = 'meta'
          AND tva.top_pvalue >= 0
          AND tva.top_pvalue <= 0.000001
          AND tva.top_phenotype NOT IN (
              SELECT analysis_id FROM analysis_metadata
              WHERE category = 'random_phenotype'
                 OR description LIKE '%random%'
          )
        ORDER BY tva.num_associations DESC, tva.top_pvalue ASC
        LIMIT 1000
    "#;
    match state
        .clickhouse
        .query(query)
        .fetch_all::<crate::clickhouse::models::AggregatedVariantRow>()
        .await
    {
        Ok(rows) => {
            let api_rows: Vec<crate::models::AggregatedVariantApi> =
                rows.into_iter().map(|r| r.to_api()).collect();
            let key = format!(
                "top_variants_agg:meta:0:0.000001:1000:none:none:{}",
                dv
            );
            if let Ok(bytes) = serde_json::to_vec(&LookupResult::new(api_rows, timer.elapsed())) {
                info!("Cache warm: top_variants_agg ({} bytes)", bytes.len());
                state.api_cache.insert(key, bytes).await;
            }
        }
        Err(e) => tracing::warn!("Cache warm failed (top_variants_agg): {}", e),
    }

    info!("Cache warming complete");
}

/// Discover analysis assets from GCS and save to JSON
async fn run_discover(output: PathBuf, filter_by_metadata: bool) -> anyhow::Result<()> {
    info!("Starting asset discovery...");

    // Load metadata for filtering if requested
    let valid_phenotypes = if filter_by_metadata {
        info!("Loading metadata to filter phenotypes...");
        let metadata = data::load_all_metadata().await?;
        info!("Loaded {} metadata records.", metadata.len());
        Some(analysis_assets::get_valid_phenotypes(&metadata))
    } else {
        None
    };

    // Discover assets
    let discovery = analysis_assets::AssetDiscovery::new()?;
    let assets = discovery.discover_all(valid_phenotypes.as_ref()).await?;

    info!(
        "Discovered {} assets across {} unique phenotypes",
        assets.assets.len(),
        assets.analysis_ids().len()
    );

    // Save to JSON
    let json = serde_json::to_string_pretty(&assets)?;
    tokio::fs::write(&output, &json).await?;
    info!("Saved assets to {:?}", output);

    // Print summary
    print_summary(&assets);

    Ok(())
}

/// Analyze/summarize discovered assets
async fn run_analyze(input: PathBuf) -> anyhow::Result<()> {
    info!("Loading assets from {:?}...", input);

    let contents = tokio::fs::read_to_string(&input).await?;
    let assets: AnalysisAssets = serde_json::from_str(&contents)?;

    print_summary(&assets);

    Ok(())
}

/// Query assets with filters and output JSON
async fn run_query_assets(
    input: PathBuf,
    ancestry: Option<String>,
    asset_type: Option<String>,
    seq_type: Option<String>,
    analysis_id: Option<String>,
    uris_only: bool,
    ids_only: bool,
    limit: Option<usize>,
    sample: Option<f64>,
) -> anyhow::Result<()> {
    let contents = tokio::fs::read_to_string(&input).await?;
    let assets: AnalysisAssets = serde_json::from_str(&contents)?;

    // Apply filters
    let filtered: Vec<_> = assets
        .assets
        .iter()
        .filter(|a| {
            // Filter by ancestry
            if let Some(ref anc) = ancestry {
                if !a.ancestry_group.to_string().eq_ignore_ascii_case(anc)
                    && !a.ancestry_group.dir_name().eq_ignore_ascii_case(anc)
                {
                    return false;
                }
            }
            // Filter by asset type (exact match with common aliases)
            if let Some(ref at) = asset_type {
                let at_lower = at.to_lowercase();
                let matches = match at_lower.as_str() {
                    "variant" => matches!(a.asset_type, crate::models::AnalysisAssetType::Variant),
                    "gene" => matches!(a.asset_type, crate::models::AnalysisAssetType::Gene),
                    "variant_exp_p" | "variantexpp" | "exp_p" | "expected_p" => {
                        matches!(a.asset_type, crate::models::AnalysisAssetType::VariantExpP)
                    }
                    "variant_ds" | "variantds" | "downsampled" => {
                        matches!(a.asset_type, crate::models::AnalysisAssetType::VariantDs)
                    }
                    "gene_exp_p" | "geneexpp" => {
                        matches!(a.asset_type, crate::models::AnalysisAssetType::GeneExpP)
                    }
                    _ => {
                        // Fallback to contains for flexibility
                        let type_str = format!("{:?}", a.asset_type).to_lowercase();
                        type_str.contains(&at_lower)
                    }
                };
                if !matches {
                    return false;
                }
            }
            // Filter by sequencing type
            if let Some(ref st) = seq_type {
                match &a.sequencing_type {
                    Some(seq) if seq.to_string().eq_ignore_ascii_case(st) => {}
                    _ => return false,
                }
            }
            // Filter by analysis ID (partial match, case-insensitive)
            if let Some(ref aid) = analysis_id {
                if !a.analysis_id.to_lowercase().contains(&aid.to_lowercase()) {
                    return false;
                }
            }
            true
        })
        .collect();

    // Apply sampling
    let sampled: Vec<_> = if let Some(frac) = sample {
        use rand::Rng;
        let mut rng = rand::rng();
        filtered
            .into_iter()
            .filter(|_| rng.random_bool(frac))
            .collect()
    } else {
        filtered
    };

    // Apply limit
    let results: Vec<_> = if let Some(n) = limit {
        sampled.into_iter().take(n).collect()
    } else {
        sampled
    };

    // Output based on mode
    if ids_only {
        // Unique analysis IDs
        let mut ids: Vec<_> = results.iter().map(|a| a.analysis_id.as_str()).collect();
        ids.sort();
        ids.dedup();
        for id in ids {
            println!("{}", id);
        }
    } else if uris_only {
        // Just URIs
        for asset in results {
            println!("{}", asset.uri);
        }
    } else {
        // Full JSON
        let json = serde_json::to_string_pretty(&results)?;
        println!("{}", json);
    }

    Ok(())
}

/// Print a summary of discovered assets
fn print_summary(assets: &AnalysisAssets) {
    use std::collections::HashMap;

    let mut by_ancestry: HashMap<String, usize> = HashMap::new();
    let mut by_asset_type: HashMap<String, usize> = HashMap::new();
    let mut by_sequencing_type: HashMap<String, usize> = HashMap::new();
    let mut unique_phenotypes = std::collections::HashSet::new();

    for asset in &assets.assets {
        *by_ancestry
            .entry(asset.ancestry_group.to_string())
            .or_insert(0) += 1;
        *by_asset_type
            .entry(format!("{:?}", asset.asset_type).to_lowercase())
            .or_insert(0) += 1;
        if let Some(ref st) = asset.sequencing_type {
            *by_sequencing_type.entry(st.to_string()).or_insert(0) += 1;
        }
        unique_phenotypes.insert(&asset.analysis_id);
    }

    println!("\n=== Asset Discovery Summary ===\n");
    println!("Total assets: {}", assets.assets.len());
    println!("Unique phenotypes: {}", unique_phenotypes.len());

    println!("\nBy Ancestry:");
    let mut ancestry_vec: Vec<_> = by_ancestry.iter().collect();
    ancestry_vec.sort_by_key(|(k, _)| k.to_string());
    for (ancestry, count) in ancestry_vec {
        println!("  {}: {}", ancestry, count);
    }

    println!("\nBy Asset Type:");
    let mut type_vec: Vec<_> = by_asset_type.iter().collect();
    type_vec.sort_by_key(|(k, _)| k.to_string());
    for (asset_type, count) in type_vec {
        println!("  {}: {}", asset_type, count);
    }

    println!("\nBy Sequencing Type:");
    let mut seq_vec: Vec<_> = by_sequencing_type.iter().collect();
    seq_vec.sort_by_key(|(k, _)| k.to_string());
    for (seq_type, count) in seq_vec {
        println!("  {}: {}", seq_type, count);
    }

    println!();
}

/// Increase file descriptor limit to handle concurrent GCS requests.
/// macOS defaults to 256 soft limit which is too low.
fn increase_fd_limit() {
    use rlimit::{Resource, setrlimit, getrlimit};

    const TARGET_LIMIT: u64 = 10240;

    match getrlimit(Resource::NOFILE) {
        Ok((soft, hard)) => {
            let new_soft = TARGET_LIMIT.min(hard);
            if soft < new_soft {
                match setrlimit(Resource::NOFILE, new_soft, hard) {
                    Ok(()) => {
                        tracing::info!("Increased file descriptor limit: {} → {}", soft, new_soft);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to increase file descriptor limit: {}", e);
                    }
                }
            }
        }
        Err(e) => {
            tracing::warn!("Failed to get file descriptor limit: {}", e);
        }
    }
}
