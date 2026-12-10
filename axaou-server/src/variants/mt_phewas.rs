//! Full variant PheWAS read live from the variant-major Hail MatrixTables.
//!
//! `GET /api/variants/associations/phewas/:variant_id/full` returns every phenotype
//! tested for a variant (not only p < 5e-8), read from
//! `{AXAOU_MT_RESULTS_BASE}/{ANC}_{genome,exome}_variant.mt`.
//!
//! The storage read is behind the [`MtLookup`] trait so the service is testable
//! without genohype. The genohype-backed implementation is a thin adapter that
//! converts genohype's `VariantPhewas`/`PhewasEntry` into [`MtVariantRow`]/[`MtPhewasEntry`].
//!
//! v1 scope (Decision 3): META genome + exome only. Other ancestries get a 400
//! ("full results are available for META only") until enabled with
//! `AXAOU_MT_ANCESTRIES` and a matching `AXAOU_MT_PVALUE_SCALE`.

use crate::api::AppState;
use crate::clickhouse::xpos::{make_variant_id, parse_variant_id, reverse_xpos};
use crate::error::AppError;
use crate::models::{AncestryGroup, Locus, VariantAssociationFullApi};
use crate::response::{LookupResult, QueryTimer};
use crate::variants::params::{parse_ancestry, SeqSelection, SeqType};
use async_trait::async_trait;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ============================================================================
// Storage boundary
// ============================================================================

/// One MT entry (one phenotype column) for a variant.
///
/// Mirrors genohype `genomic::phewas::PhewasEntry`. `pvalue_raw` is exactly as stored
/// (natural-log p for META; see [`PvalueScale`]); NaN when missing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MtPhewasEntry {
    pub phenoname: String,
    pub category: Option<String>,
    pub hq_pheno: Option<bool>,
    pub pvalue_raw: f64,
    pub beta: Option<f64>,
    pub se: Option<f64>,
    pub n: Option<i32>,
    pub n_pops: Option<i32>,
    pub af_allele2: Option<f64>,
    pub af_cases: Option<f64>,
    pub af_controls: Option<f64>,
    pub ac_allele2: Option<f64>,
    pub hq_exp_ac: Option<bool>,
    pub pvalue_het: Option<f64>,
    pub q: Option<f64>,
    pub is_spa: Option<bool>,
}

/// One MT row (all phenotype columns) for a variant.
///
/// Mirrors genohype `genomic::phewas::VariantPhewas`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MtVariantRow {
    pub contig: String,
    pub position: i32,
    pub ref_allele: String,
    pub alt_allele: String,
    pub n_cols: usize,
    pub entries: Vec<MtPhewasEntry>,
}

/// Point lookup of one variant row in a variant-major MatrixTable.
#[async_trait]
pub trait MtLookup: Send + Sync {
    /// `Ok(None)` when the variant is not in the MT (an expected miss, not an error).
    async fn lookup(
        &self,
        mt_path: &str,
        contig: &str,
        pos: i32,
        r: &str,
        a: &str,
    ) -> Result<Option<MtVariantRow>, AppError>;

    /// Open the MT and load its metadata/index so later lookups are warm.
    async fn preload(&self, mt_path: &str) -> Result<(), AppError>;
}

/// Lookup that always reports the full PheWAS as unavailable (503). Useful to
/// disable the feature or in tests; production uses [`GenohypeMtLookup`].
#[allow(dead_code)]
pub struct UnavailableMtLookup;

#[allow(dead_code)]
impl UnavailableMtLookup {
    fn err() -> AppError {
        AppError::Unavailable {
            message: "Full PheWAS (MatrixTable reader) is not yet available on this server"
                .to_string(),
            retry_after_secs: None,
        }
    }
}

#[async_trait]
impl MtLookup for UnavailableMtLookup {
    async fn lookup(
        &self,
        _mt_path: &str,
        _contig: &str,
        _pos: i32,
        _r: &str,
        _a: &str,
    ) -> Result<Option<MtVariantRow>, AppError> {
        Err(Self::err())
    }

    async fn preload(&self, _mt_path: &str) -> Result<(), AppError> {
        Err(Self::err())
    }
}

/// genohype-backed [`MtLookup`] (`HailClient::query_variant_phewas`).
///
/// Uses its own `HailClient` rather than `AppState::hail_client`: that one is owned
/// by value by `AppState`, and genohype keeps MatrixTables in a separate
/// single-flight LRU from Hail Tables anyway, so a dedicated client costs nothing
/// and keeps MT handles isolated from the slow-path table cache.
pub struct GenohypeMtLookup {
    client: genohype_core::genomic::HailClient,
}

impl GenohypeMtLookup {
    pub fn new() -> Self {
        Self {
            // Locus-table capacity is unused here (MTs have their own cache).
            client: genohype_core::genomic::HailClient::new(1),
        }
    }
}

impl Default for GenohypeMtLookup {
    fn default() -> Self {
        Self::new()
    }
}

impl From<genohype_core::genomic::PhewasEntry> for MtPhewasEntry {
    fn from(e: genohype_core::genomic::PhewasEntry) -> Self {
        Self {
            phenoname: e.phenoname,
            category: e.category,
            hq_pheno: e.hq_pheno,
            pvalue_raw: e.pvalue_raw,
            beta: e.beta,
            se: e.se,
            n: e.n,
            n_pops: e.n_pops,
            af_allele2: e.af_allele2,
            af_cases: e.af_cases,
            af_controls: e.af_controls,
            ac_allele2: e.ac_allele2,
            hq_exp_ac: e.hq_exp_ac,
            pvalue_het: e.pvalue_het,
            q: e.q,
            is_spa: e.is_spa,
        }
    }
}

impl From<genohype_core::genomic::VariantPhewas> for MtVariantRow {
    fn from(v: genohype_core::genomic::VariantPhewas) -> Self {
        Self {
            contig: v.contig,
            position: v.position,
            ref_allele: v.ref_allele,
            alt_allele: v.alt_allele,
            n_cols: v.n_cols,
            entries: v.entries.into_iter().map(Into::into).collect(),
        }
    }
}

#[async_trait]
impl MtLookup for GenohypeMtLookup {
    /// Decode/IO failures map to `AppError::HailDecoder` (500); slow or not-yet-open
    /// MTs are turned into 504/503 by the service's timeout.
    async fn lookup(
        &self,
        mt_path: &str,
        contig: &str,
        pos: i32,
        r: &str,
        a: &str,
    ) -> Result<Option<MtVariantRow>, AppError> {
        Ok(self
            .client
            .query_variant_phewas(mt_path, contig, pos, r, a)
            .await?
            .map(Into::into))
    }

    async fn preload(&self, mt_path: &str) -> Result<(), AppError> {
        Ok(self.client.open_matrix_table(mt_path).await?)
    }
}

// ============================================================================
// Configuration
// ============================================================================

/// How the MT `Pvalue` entry field is stored. Configured per dataset, never inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PvalueScale {
    /// Natural-log p (META): `p = exp(raw)`.
    Ln,
    /// Raw p in [0, 1] (SAIGE per-ancestry MTs, e.g. EUR; unsupported in v1).
    Linear,
}

impl PvalueScale {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ln" | "log" | "natural_log" => Some(PvalueScale::Ln),
            "linear" | "raw" => Some(PvalueScale::Linear),
            _ => None,
        }
    }
}

pub const DEFAULT_MT_RESULTS_BASE: &str = "gs://aou_results/414k/mt_results";

/// Server-side configuration for the full PheWAS, from env vars with defaults.
#[derive(Debug, Clone)]
pub struct MtPhewasConfig {
    /// `AXAOU_MT_RESULTS_BASE` (default `gs://aou_results/414k/mt_results`).
    pub results_base: String,
    /// `AXAOU_MT_PRELOAD` (default `META_genome,META_exome`; `none` disables).
    pub preload: Vec<(AncestryGroup, SeqType)>,
    /// `AXAOU_MT_LOOKUP_TIMEOUT_SECS` (default 20).
    pub lookup_timeout: Duration,
    /// `AXAOU_MT_CACHE_MB` (default 256): response cache budget.
    pub cache_mb: u64,
    /// `AXAOU_MT_ANCESTRIES` (default `META`): ancestries served by `/full`.
    pub enabled_ancestries: Vec<AncestryGroup>,
    /// `AXAOU_MT_PVALUE_SCALE` (default `META=ln`), e.g. `META=ln,EUR_genome=linear`.
    /// Keys are `{ANC}` or `{ANC}_{seq}`; unlisted datasets are `linear`.
    pub pvalue_scales: HashMap<String, PvalueScale>,
}

impl Default for MtPhewasConfig {
    fn default() -> Self {
        Self {
            results_base: DEFAULT_MT_RESULTS_BASE.to_string(),
            preload: vec![
                (AncestryGroup::Meta, SeqType::Genome),
                (AncestryGroup::Meta, SeqType::Exome),
            ],
            lookup_timeout: Duration::from_secs(20),
            cache_mb: 256,
            enabled_ancestries: vec![AncestryGroup::Meta],
            pvalue_scales: HashMap::from([("META".to_string(), PvalueScale::Ln)]),
        }
    }
}

/// Parse `META_genome` style dataset names.
fn parse_dataset(s: &str) -> Option<(AncestryGroup, SeqType)> {
    let (anc, seq) = s.trim().split_once('_')?;
    Some((AncestryGroup::from_dir_name(anc)?, SeqType::parse(seq)?))
}

impl MtPhewasConfig {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Build from an env-like lookup. Invalid values are logged and the default kept,
    /// so a typo never prevents the server from starting.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut cfg = Self::default();

        if let Some(v) = get("AXAOU_MT_RESULTS_BASE").filter(|v| !v.trim().is_empty()) {
            cfg.results_base = v.trim().trim_end_matches('/').to_string();
        }
        if let Some(v) = get("AXAOU_MT_PRELOAD") {
            let v = v.trim();
            if v.is_empty() || v.eq_ignore_ascii_case("none") {
                cfg.preload.clear();
            } else {
                cfg.preload = v
                    .split(',')
                    .filter(|s| !s.trim().is_empty())
                    .filter_map(|s| {
                        let parsed = parse_dataset(s);
                        if parsed.is_none() {
                            tracing::warn!("AXAOU_MT_PRELOAD: ignoring invalid dataset '{}'", s);
                        }
                        parsed
                    })
                    .collect();
            }
        }
        if let Some(v) = get("AXAOU_MT_LOOKUP_TIMEOUT_SECS") {
            match v.trim().parse::<f64>() {
                Ok(secs) if secs > 0.0 && secs.is_finite() => {
                    cfg.lookup_timeout = Duration::from_secs_f64(secs)
                }
                _ => tracing::warn!("AXAOU_MT_LOOKUP_TIMEOUT_SECS: invalid '{}'", v),
            }
        }
        if let Some(v) = get("AXAOU_MT_CACHE_MB") {
            match v.trim().parse::<u64>() {
                Ok(mb) => cfg.cache_mb = mb,
                Err(_) => tracing::warn!("AXAOU_MT_CACHE_MB: invalid '{}'", v),
            }
        }
        if let Some(v) = get("AXAOU_MT_ANCESTRIES") {
            let parsed: Vec<AncestryGroup> = v
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .filter_map(|s| {
                    let a = AncestryGroup::from_dir_name(s.trim());
                    if a.is_none() {
                        tracing::warn!("AXAOU_MT_ANCESTRIES: ignoring invalid ancestry '{}'", s);
                    }
                    a
                })
                .collect();
            cfg.enabled_ancestries = parsed;
        }
        if let Some(v) = get("AXAOU_MT_PVALUE_SCALE") {
            for item in v.split(',').filter(|s| !s.trim().is_empty()) {
                let parsed = item.split_once('=').and_then(|(k, s)| {
                    let k = k.trim();
                    let key_ok = AncestryGroup::from_dir_name(k).is_some() || parse_dataset(k).is_some();
                    let key = match parse_dataset(k) {
                        Some((a, seq)) => format!("{}_{}", a.dir_name(), seq.as_str()),
                        None => k.to_ascii_uppercase(),
                    };
                    key_ok.then_some(key).zip(PvalueScale::parse(s))
                });
                match parsed {
                    Some((key, scale)) => {
                        cfg.pvalue_scales.insert(key, scale);
                    }
                    None => tracing::warn!("AXAOU_MT_PVALUE_SCALE: ignoring invalid '{}'", item),
                }
            }
        }
        cfg
    }

    /// `{base}/{ANC}_{seq}_variant.mt`. Inputs are enums, never raw request strings.
    pub fn mt_path(&self, ancestry: AncestryGroup, seq: SeqType) -> String {
        format!(
            "{}/{}",
            self.results_base.trim_end_matches('/'),
            mt_table_name(ancestry, seq)
        )
    }

    pub fn scale_for(&self, ancestry: AncestryGroup, seq: SeqType) -> PvalueScale {
        self.pvalue_scales
            .get(&format!("{}_{}", ancestry.dir_name(), seq.as_str()))
            .or_else(|| self.pvalue_scales.get(ancestry.dir_name()))
            .copied()
            .unwrap_or(PvalueScale::Linear)
    }

    pub fn is_enabled(&self, ancestry: AncestryGroup) -> bool {
        self.enabled_ancestries.contains(&ancestry)
    }
}

/// `{ANC}_{seq}_variant.mt`
pub fn mt_table_name(ancestry: AncestryGroup, seq: SeqType) -> String {
    format!("{}_{}_variant.mt", ancestry.dir_name(), seq.as_str())
}

// ============================================================================
// Pure conversion / merge logic
// ============================================================================

/// `(pvalue, neg_log10_p)` from a stored p, or `None` if it is missing/invalid.
///
/// For `Ln`, `neg_log10_p = -ln(p) / ln(10)` is exact even when `exp` underflows
/// to 0 (ln p < ~-745). For `Linear`, p = 0 maps to `-log10(f64::MIN_POSITIVE)`.
pub fn convert_pvalue(raw: f64, scale: PvalueScale) -> Option<(f64, f64)> {
    if !raw.is_finite() {
        return None;
    }
    match scale {
        PvalueScale::Ln => Some((raw.exp(), -raw / std::f64::consts::LN_10 + 0.0)),
        PvalueScale::Linear => {
            if raw < 0.0 {
                return None;
            }
            Some((raw, -raw.max(f64::MIN_POSITIVE).log10() + 0.0))
        }
    }
}

fn finite(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite())
}

/// The requested variant, normalised for MT lookup and response rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantKey {
    /// `chrN` (GRCh38 MT locus format)
    pub contig: String,
    pub position: i32,
    pub ref_allele: String,
    pub alt_allele: String,
}

impl VariantKey {
    pub fn parse(variant_id: &str) -> Result<Self, AppError> {
        let (xpos, r, a) = parse_variant_id(variant_id.trim())
            .map_err(|e| AppError::BadRequest(e.to_string()))?;
        let (contig, position) = reverse_xpos(xpos);
        if r.is_empty() || a.is_empty() {
            return Err(AppError::BadRequest(format!(
                "Invalid variant ID '{}': empty allele",
                variant_id
            )));
        }
        Ok(Self {
            contig: format!("chr{}", contig),
            position: position as i32,
            ref_allele: r.to_ascii_uppercase(),
            alt_allele: a.to_ascii_uppercase(),
        })
    }

    pub fn variant_id(&self) -> String {
        make_variant_id(
            &self.contig,
            self.position as u32,
            &self.ref_allele,
            &self.alt_allele,
        )
    }
}

/// Convert one MT entry to an API row; `None` if it should be dropped
/// (random phenotype unless requested, or null/non-finite p).
pub fn entry_to_row(
    key: &VariantKey,
    entry: &MtPhewasEntry,
    ancestry: AncestryGroup,
    seq: SeqType,
    scale: PvalueScale,
    include_random: bool,
) -> Option<VariantAssociationFullApi> {
    if !include_random && entry.category.as_deref() == Some("random_phenotype") {
        return None;
    }
    let (pvalue, neg_log10_p) = convert_pvalue(entry.pvalue_raw, scale)?;
    Some(VariantAssociationFullApi {
        variant_id: key.variant_id(),
        locus: Locus::new(key.contig.clone(), key.position as u32),
        ref_allele: key.ref_allele.clone(),
        alt: key.alt_allele.clone(),
        pvalue,
        beta: finite(entry.beta),
        se: finite(entry.se),
        af: finite(entry.af_allele2),
        phenotype: entry.phenoname.clone(),
        ancestry: ancestry.to_string(),
        sequencing_type: seq.as_str().to_string(),
        neg_log10_p,
        n: entry.n,
        n_pops: entry.n_pops,
        hq_exp_ac: entry.hq_exp_ac,
        af_cases: finite(entry.af_cases),
        af_controls: finite(entry.af_controls),
        q: finite(entry.q),
        // Stored on the same scale as Pvalue (META: ln p_het == -Q/2 for 3 pops).
        pvalue_het: finite(entry.pvalue_het)
            .and_then(|raw| convert_pvalue(raw, scale))
            .map(|(p, _)| p),
        hq_pheno: entry.hq_pheno.unwrap_or(true),
    })
}

/// Merge per-source rows keeping the smallest p per phenotype (compared on
/// `neg_log10_p`, which stays exact under underflow). Earlier sources win ties.
pub fn merge_min_p(
    sources: Vec<Vec<VariantAssociationFullApi>>,
) -> Vec<VariantAssociationFullApi> {
    let mut best: HashMap<String, VariantAssociationFullApi> = HashMap::new();
    for rows in sources {
        for row in rows {
            match best.get(&row.phenotype) {
                Some(existing) if existing.neg_log10_p >= row.neg_log10_p => {}
                _ => {
                    best.insert(row.phenotype.clone(), row);
                }
            }
        }
    }
    best.into_values().collect()
}

/// Ascending p, ties (including underflowed zeros) by `neg_log10_p` descending,
/// then phenotype for determinism.
pub fn sort_rows(rows: &mut [VariantAssociationFullApi]) {
    rows.sort_by(|a, b| {
        a.pvalue
            .partial_cmp(&b.pvalue)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.neg_log10_p
                    .partial_cmp(&a.neg_log10_p)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.phenotype.cmp(&b.phenotype))
    });
}

// ============================================================================
// Service
// ============================================================================

/// A computed full PheWAS (cached).
#[derive(Debug, Clone, Default)]
pub struct FullPhewas {
    pub rows: Vec<VariantAssociationFullApi>,
    /// Max column count over the MTs that contained the variant.
    pub n_cols: Option<usize>,
    /// MT names that contained the variant, e.g. `META_genome_variant.mt`.
    pub source_tables: Vec<String>,
    /// Non-fatal source failures (results are partial and not cached).
    pub warnings: Vec<String>,
}

impl FullPhewas {
    /// Approximate size in KB, for the cache weigher.
    fn weight_kb(&self) -> u32 {
        let bytes: usize = self
            .rows
            .iter()
            .map(|r| 400 + r.phenotype.len())
            .sum::<usize>()
            + 256;
        (bytes / 1024).max(1).min(u32::MAX as usize) as u32
    }
}

pub struct MtPhewasService {
    cfg: MtPhewasConfig,
    lookup: Arc<dyn MtLookup>,
    cache: moka::future::Cache<String, Arc<FullPhewas>>,
    /// Per-MT open tracking, used to tell "still loading" (503) from "slow" (504).
    open_state: Arc<Mutex<HashMap<String, OpenState>>>,
}

/// Whether an open attempt for an MT path has finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenState {
    /// A preload/open is in flight.
    Loading,
    /// An open attempt finished (success or failure).
    Settled,
}

impl MtPhewasService {
    pub fn new(cfg: MtPhewasConfig, lookup: Arc<dyn MtLookup>) -> Self {
        let cache = moka::future::Cache::builder()
            .max_capacity(cfg.cache_mb.saturating_mul(1024))
            .time_to_live(Duration::from_secs(24 * 60 * 60))
            .weigher(|_k: &String, v: &Arc<FullPhewas>| v.weight_kb())
            .build();
        Self {
            cfg,
            lookup,
            cache,
            open_state: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn config(&self) -> &MtPhewasConfig {
        &self.cfg
    }

    /// Clear the response cache (called by `POST /api/admin/cache/clear`).
    pub fn clear_cache(&self) {
        self.cache.invalidate_all();
    }

    fn set_state(&self, path: &str, state: OpenState) {
        let mut m = self.open_state.lock().unwrap_or_else(|e| e.into_inner());
        m.insert(path.to_string(), state);
    }

    fn is_settled(&self, path: &str) -> bool {
        let m = self.open_state.lock().unwrap_or_else(|e| e.into_inner());
        m.get(path) == Some(&OpenState::Settled)
    }

    /// First use of a path that was never preloaded: mark it `Loading` and track the
    /// open in the background (`preload` joins genohype's single-flight open), so a
    /// timed-out lookup can later tell whether the open itself has finished.
    fn track_open_if_new(&self, path: &str) {
        {
            let mut m = self.open_state.lock().unwrap_or_else(|e| e.into_inner());
            if m.contains_key(path) {
                return;
            }
            m.insert(path.to_string(), OpenState::Loading);
        }
        let lookup = Arc::clone(&self.lookup);
        let state = Arc::clone(&self.open_state);
        let path = path.to_string();
        tokio::spawn(async move {
            if let Err(e) = lookup.preload(&path).await {
                tracing::warn!("MT open failed for {}: {}", path, e);
            }
            let mut m = state.lock().unwrap_or_else(|e| e.into_inner());
            m.insert(path, OpenState::Settled);
        });
    }

    /// Preload the configured MTs concurrently. Intended for `tokio::spawn` at startup;
    /// never blocks readiness. Failures are logged; requests open MTs on demand.
    pub async fn preload_all(self: Arc<Self>) {
        let tasks = self.cfg.preload.iter().map(|&(anc, seq)| {
            let svc = Arc::clone(&self);
            async move {
                let path = svc.cfg.mt_path(anc, seq);
                let start = std::time::Instant::now();
                svc.set_state(&path, OpenState::Loading);
                let res = svc.lookup.preload(&path).await;
                // Failed preloads also settle: later timeouts are then 504, not an
                // endless 503 "still loading" (genohype retries the open on demand).
                svc.set_state(&path, OpenState::Settled);
                match res {
                    Ok(()) => {
                        tracing::info!(
                            "Preloaded MT {} in {:.2}s",
                            path,
                            start.elapsed().as_secs_f64()
                        );
                    }
                    Err(e) => tracing::warn!("MT preload failed for {}: {}", path, e),
                }
            }
        });
        futures::future::join_all(tasks).await;
    }

    fn check_enabled(&self, ancestry: AncestryGroup) -> Result<(), AppError> {
        if self.cfg.is_enabled(ancestry) {
            return Ok(());
        }
        let enabled: Vec<String> = self
            .cfg
            .enabled_ancestries
            .iter()
            .map(|a| a.to_string())
            .collect();
        Err(AppError::BadRequest(format!(
            "Full PheWAS results are not available for ancestry_group '{}' (available: {})",
            ancestry,
            if enabled.is_empty() {
                "none".to_string()
            } else {
                enabled.join(", ")
            }
        )))
    }

    fn cache_key(
        &self,
        key: &VariantKey,
        ancestry: AncestryGroup,
        seq: SeqSelection,
        include_random: bool,
    ) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            key.variant_id(),
            ancestry,
            seq.key(),
            include_random,
            self.cfg.results_base
        )
    }

    /// Look up one MT with the configured timeout.
    ///
    /// Timeout → 503 + `Retry-After: 2` while the MT's open/preload is still in
    /// progress (or was never attempted), 504 once an open attempt has finished
    /// (success or failure).
    ///
    /// Note: `tokio::time::timeout` only stops waiting; it does not cancel the
    /// underlying `spawn_blocking` read in genohype. That is acceptable: the work is
    /// bounded by genohype's single-flight MT open and its caches.
    async fn lookup_mt(
        &self,
        path: &str,
        key: &VariantKey,
    ) -> Result<Option<MtVariantRow>, AppError> {
        self.track_open_if_new(path);
        let fut = self.lookup.lookup(
            path,
            &key.contig,
            key.position,
            &key.ref_allele,
            &key.alt_allele,
        );
        match tokio::time::timeout(self.cfg.lookup_timeout, fut).await {
            Ok(res) => {
                self.set_state(path, OpenState::Settled);
                res
            }
            Err(_) if !self.is_settled(path) => Err(AppError::Unavailable {
                message: format!(
                    "{} is still loading; retry shortly",
                    path.rsplit('/').next().unwrap_or(path)
                ),
                retry_after_secs: Some(2),
            }),
            Err(_) => Err(AppError::Timeout(format!(
                "MatrixTable lookup exceeded {:.0}s",
                self.cfg.lookup_timeout.as_secs_f64()
            ))),
        }
    }

    /// Full PheWAS for a variant. Validates the variant and ancestry before
    /// building any storage path.
    pub async fn full_phewas(
        &self,
        variant_id: &str,
        ancestry: AncestryGroup,
        seq: SeqSelection,
        include_random: bool,
    ) -> Result<Arc<FullPhewas>, AppError> {
        let key = VariantKey::parse(variant_id)?;
        self.check_enabled(ancestry)?;

        let cache_key = self.cache_key(&key, ancestry, seq, include_random);
        if let Some(hit) = self.cache.get(&cache_key).await {
            return Ok(hit);
        }

        let seqs = seq.seq_types();
        let lookups = seqs.iter().map(|&s| {
            let path = self.cfg.mt_path(ancestry, s);
            let key = &key;
            async move {
                let res = self.lookup_mt(&path, key).await;
                (s, res)
            }
        });
        let results = futures::future::join_all(lookups).await;

        let mut sources = Vec::new();
        let mut source_tables = Vec::new();
        let mut warnings = Vec::new();
        let mut n_cols: Option<usize> = None;
        let mut errors = Vec::new();
        for (s, res) in results {
            let table = mt_table_name(ancestry, s);
            match res {
                Ok(Some(row)) => {
                    let scale = self.cfg.scale_for(ancestry, s);
                    n_cols = Some(n_cols.unwrap_or(0).max(row.n_cols));
                    source_tables.push(table);
                    sources.push(
                        row.entries
                            .iter()
                            .filter_map(|e| entry_to_row(&key, e, ancestry, s, scale, include_random))
                            .collect::<Vec<_>>(),
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Full PheWAS lookup failed for {}: {}", table, e);
                    warnings.push(format!("{}: {}", table, e));
                    errors.push(e);
                }
            }
        }

        if errors.len() == seqs.len() {
            // Every source failed: surface the first error (status per its variant).
            return Err(errors.into_iter().next().expect("non-empty"));
        }

        let mut rows = merge_min_p(sources);
        sort_rows(&mut rows);
        let result = Arc::new(FullPhewas {
            rows,
            n_cols,
            source_tables,
            warnings,
        });
        if result.warnings.is_empty() {
            self.cache.insert(cache_key, Arc::clone(&result)).await;
        }
        Ok(result)
    }

    /// One phenotype's row from the (cached) full PheWAS. Random phenotypes are
    /// excluded, as in `/full`.
    pub async fn lookup_one(
        &self,
        variant_id: &str,
        ancestry: AncestryGroup,
        seq: SeqSelection,
        phenotype: &str,
    ) -> Result<Option<VariantAssociationFullApi>, AppError> {
        let full = self.full_phewas(variant_id, ancestry, seq, false).await?;
        Ok(full.rows.iter().find(|r| r.phenotype == phenotype).cloned())
    }
}

// ============================================================================
// HTTP handler
// ============================================================================

/// Query parameters for `/phewas/:variant_id/full`.
#[derive(Debug, Deserialize)]
pub struct FullPhewasQuery {
    /// Default `meta`. v1 serves META only (other values → 400).
    pub ancestry_group: Option<String>,
    /// `genome|exome|both` (also `genomes|exomes|exomes_and_genomes`). Default `both`.
    pub sequencing_type: Option<String>,
    /// Include `random_phenotype` columns (debugging). Default false.
    pub include_random: Option<bool>,
}

/// GET /api/variants/associations/phewas/:variant_id/full
///
/// Every phenotype tested for the variant, read from the variant-major MatrixTables.
/// `both` merges genome and exome keeping the min p per phenotype (row's
/// `sequencing_type` is the winning source). Absent variant → 200 with `count: 0`.
pub async fn get_phewas_full_by_variant(
    State(state): State<Arc<AppState>>,
    Path(variant_id): Path<String>,
    Query(params): Query<FullPhewasQuery>,
) -> Result<Response, AppError> {
    let timer = QueryTimer::start();
    let ancestry = parse_ancestry(
        params
            .ancestry_group
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("meta"),
    )?;
    let seq = SeqSelection::parse(
        params
            .sequencing_type
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("both"),
    )?;

    let full = state
        .mt_phewas
        .full_phewas(
            &variant_id,
            ancestry,
            seq,
            params.include_random.unwrap_or(false),
        )
        .await?;

    let rows: Vec<&VariantAssociationFullApi> = full.rows.iter().collect();
    let mut result = LookupResult::with_source(rows, timer.elapsed(), "hail_mt");
    result.total_tested = Some(full.rows.len());
    result.n_cols = full.n_cols;
    result.source_tables = Some(full.source_tables.clone());
    if !full.warnings.is_empty() {
        result.warnings = Some(full.warnings.clone());
    }
    let body =
        serde_json::to_vec(&result).map_err(|e| AppError::DataTransformError(e.to_string()))?;

    // Partial results (one source failed) must not be cached by clients.
    let cache_control = if full.warnings.is_empty() {
        "public, max-age=86400"
    } else {
        "no-store"
    };
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
            (header::CACHE_CONTROL, HeaderValue::from_static(cache_control)),
        ],
        body,
    )
        .into_response())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::AnalysisAssets;
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get;
    use axum::Router;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::RwLock;
    use tower::ServiceExt;

    fn entry(name: &str, lnp: f64) -> MtPhewasEntry {
        MtPhewasEntry {
            phenoname: name.to_string(),
            category: Some("mcc2_phecodex".to_string()),
            hq_pheno: Some(true),
            pvalue_raw: lnp,
            beta: Some(0.5),
            se: Some(0.1),
            n: Some(1000),
            af_allele2: Some(0.01),
            ..Default::default()
        }
    }

    fn key() -> VariantKey {
        VariantKey::parse("chr11-1219991-G-T").unwrap()
    }

    fn row_for(seq: SeqType, name: &str, lnp: f64) -> VariantAssociationFullApi {
        entry_to_row(
            &key(),
            &entry(name, lnp),
            AncestryGroup::Meta,
            seq,
            PvalueScale::Ln,
            false,
        )
        .unwrap()
    }

    // ---- pure logic ----

    #[test]
    fn ln_scale_matches_fast_path() {
        let (p, nl) = convert_pvalue(-107.766, PvalueScale::Ln).unwrap();
        assert!((p / 1.5769e-47 - 1.0).abs() < 1e-3, "{p}");
        assert!((nl - 46.802).abs() < 1e-3, "{nl}");
    }

    #[test]
    fn ln_scale_underflow_is_exact_in_neg_log10() {
        let (p, nl) = convert_pvalue(-800.0, PvalueScale::Ln).unwrap();
        assert_eq!(p, 0.0);
        assert!((nl - 347.4355).abs() < 1e-3, "{nl}");
    }

    #[test]
    fn ln_zero_gives_positive_zero() {
        let (p, nl) = convert_pvalue(0.0, PvalueScale::Ln).unwrap();
        assert_eq!(p, 1.0);
        assert!(nl == 0.0 && nl.is_sign_positive());
    }

    #[test]
    fn linear_scale() {
        let (p, nl) = convert_pvalue(1e-8, PvalueScale::Linear).unwrap();
        assert_eq!(p, 1e-8);
        assert!((nl - 8.0).abs() < 1e-9);
        assert!(convert_pvalue(-0.5, PvalueScale::Linear).is_none());
        let (p0, nl0) = convert_pvalue(0.0, PvalueScale::Linear).unwrap();
        assert_eq!(p0, 0.0);
        assert!(nl0.is_finite() && nl0 > 300.0);
    }

    #[test]
    fn non_finite_p_dropped() {
        assert!(convert_pvalue(f64::NAN, PvalueScale::Ln).is_none());
        assert!(convert_pvalue(f64::NEG_INFINITY, PvalueScale::Ln).is_none());
        let e = MtPhewasEntry {
            pvalue_raw: f64::NAN,
            ..entry("X", 0.0)
        };
        assert!(entry_to_row(&key(), &e, AncestryGroup::Meta, SeqType::Genome, PvalueScale::Ln, false).is_none());
    }

    #[test]
    fn random_phenotype_filter_and_hq_flag() {
        let mut e = entry("random_0.5_1e-04_1", -1.0);
        e.category = Some("random_phenotype".to_string());
        assert!(entry_to_row(&key(), &e, AncestryGroup::Meta, SeqType::Genome, PvalueScale::Ln, false).is_none());
        assert!(entry_to_row(&key(), &e, AncestryGroup::Meta, SeqType::Genome, PvalueScale::Ln, true).is_some());

        let mut lowq = entry("3011099", -1.0);
        lowq.hq_pheno = Some(false);
        let r = entry_to_row(&key(), &lowq, AncestryGroup::Meta, SeqType::Genome, PvalueScale::Ln, false).unwrap();
        assert!(!r.hq_pheno);
    }

    #[test]
    fn non_finite_extras_become_none() {
        let mut e = entry("A", -1.0);
        e.beta = Some(f64::NAN);
        e.se = Some(f64::INFINITY);
        e.af_allele2 = None;
        let r = entry_to_row(&key(), &e, AncestryGroup::Meta, SeqType::Exome, PvalueScale::Ln, false).unwrap();
        assert_eq!((r.beta, r.se, r.af), (None, None, None));
        assert_eq!(r.sequencing_type, "exome");
        assert_eq!(r.ancestry, "meta");
        assert_eq!(r.variant_id, "chr11-1219991-G-T");
        assert_eq!(r.locus.contig, "chr11");
        let json = serde_json::to_value(&r).unwrap();
        assert!(json["beta"].is_null());
        assert_eq!(json["ref"], "G");
    }

    #[test]
    fn pvalue_het_uses_dataset_scale() {
        let mut e = entry("A", -1.0);
        e.pvalue_het = Some(-1.6578882749171897);
        let r = entry_to_row(&key(), &e, AncestryGroup::Meta, SeqType::Genome, PvalueScale::Ln, false).unwrap();
        assert!((r.pvalue_het.unwrap() - 0.19054).abs() < 1e-4);
        e.pvalue_het = Some(0.25);
        e.pvalue_raw = 0.01;
        let r = entry_to_row(&key(), &e, AncestryGroup::Eur, SeqType::Genome, PvalueScale::Linear, false).unwrap();
        assert_eq!(r.pvalue_het, Some(0.25));
    }

    #[test]
    fn both_merge_keeps_min_p_and_winner_seq() {
        let genome = vec![row_for(SeqType::Genome, "A", -10.0), row_for(SeqType::Genome, "B", -2.0)];
        let exome = vec![
            row_for(SeqType::Exome, "A", -5.0),
            row_for(SeqType::Exome, "B", -20.0),
            row_for(SeqType::Exome, "C", -1.0),
        ];
        let mut merged = merge_min_p(vec![genome, exome]);
        sort_rows(&mut merged);
        let got: Vec<(&str, &str)> = merged
            .iter()
            .map(|r| (r.phenotype.as_str(), r.sequencing_type.as_str()))
            .collect();
        assert_eq!(got, vec![("B", "exome"), ("A", "genome"), ("C", "exome")]);
    }

    #[test]
    fn merge_tie_prefers_first_source() {
        let merged = merge_min_p(vec![
            vec![row_for(SeqType::Genome, "A", -3.0)],
            vec![row_for(SeqType::Exome, "A", -3.0)],
        ]);
        assert_eq!(merged[0].sequencing_type, "genome");
    }

    #[test]
    fn sort_orders_underflowed_zeros_by_neg_log10() {
        let mut rows = vec![
            row_for(SeqType::Genome, "small", -1.0),
            row_for(SeqType::Genome, "z800", -800.0),
            row_for(SeqType::Genome, "z900", -900.0),
            row_for(SeqType::Genome, "mid", -50.0),
        ];
        sort_rows(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.phenotype.as_str()).collect();
        assert_eq!(names, vec!["z900", "z800", "mid", "small"]);
    }

    #[test]
    fn path_format_and_scale_config() {
        let cfg = MtPhewasConfig::default();
        assert_eq!(
            cfg.mt_path(AncestryGroup::Meta, SeqType::Exome),
            "gs://aou_results/414k/mt_results/META_exome_variant.mt"
        );
        assert_eq!(cfg.scale_for(AncestryGroup::Meta, SeqType::Genome), PvalueScale::Ln);
        assert_eq!(cfg.scale_for(AncestryGroup::Eur, SeqType::Genome), PvalueScale::Linear);
        assert!(cfg.is_enabled(AncestryGroup::Meta));
        assert!(!cfg.is_enabled(AncestryGroup::Eur));
    }

    #[test]
    fn config_from_env() {
        let env: HashMap<&str, &str> = HashMap::from([
            ("AXAOU_MT_RESULTS_BASE", "gs://bucket/mts/"),
            ("AXAOU_MT_PRELOAD", "META_genome, EUR_exomes, bogus"),
            ("AXAOU_MT_LOOKUP_TIMEOUT_SECS", "5"),
            ("AXAOU_MT_CACHE_MB", "64"),
            ("AXAOU_MT_ANCESTRIES", "meta,eur"),
            ("AXAOU_MT_PVALUE_SCALE", "EUR_genome=ln,afr=linear,x=ln"),
        ]);
        let cfg = MtPhewasConfig::from_lookup(|k| env.get(k).map(|v| v.to_string()));
        assert_eq!(cfg.results_base, "gs://bucket/mts");
        assert_eq!(
            cfg.preload,
            vec![(AncestryGroup::Meta, SeqType::Genome), (AncestryGroup::Eur, SeqType::Exome)]
        );
        assert_eq!(cfg.lookup_timeout, Duration::from_secs(5));
        assert_eq!(cfg.cache_mb, 64);
        assert_eq!(cfg.enabled_ancestries, vec![AncestryGroup::Meta, AncestryGroup::Eur]);
        assert_eq!(cfg.scale_for(AncestryGroup::Eur, SeqType::Genome), PvalueScale::Ln);
        assert_eq!(cfg.scale_for(AncestryGroup::Eur, SeqType::Exome), PvalueScale::Linear);
        assert_eq!(cfg.scale_for(AncestryGroup::Meta, SeqType::Exome), PvalueScale::Ln);
        assert!(!cfg.pvalue_scales.contains_key("X"));

        let none = MtPhewasConfig::from_lookup(|k| (k == "AXAOU_MT_PRELOAD").then(|| "none".to_string()));
        assert!(none.preload.is_empty());
        let dflt = MtPhewasConfig::from_lookup(|_| None);
        assert_eq!(dflt.results_base, DEFAULT_MT_RESULTS_BASE);
        assert_eq!(dflt.lookup_timeout, Duration::from_secs(20));
        assert_eq!(dflt.cache_mb, 256);
        assert_eq!(dflt.preload.len(), 2);
    }

    #[test]
    fn variant_key_normalises() {
        let k = VariantKey::parse("11-1219991-g-t").unwrap();
        assert_eq!(k.contig, "chr11");
        assert_eq!(k.variant_id(), "chr11-1219991-G-T");
        assert_eq!(VariantKey::parse("chrX-5-A-C").unwrap().contig, "chrX");
        assert!(matches!(VariantKey::parse("../x"), Err(AppError::BadRequest(_))));
        assert!(matches!(VariantKey::parse("chr1-12-A-"), Err(AppError::BadRequest(_))));
    }

    // ---- service with fake lookups ----

    /// Fake keyed by MT file name (last path segment).
    #[derive(Default)]
    struct FakeLookup {
        rows: HashMap<String, MtVariantRow>,
        fail: HashSet<String>,
        sleep: Option<Duration>,
        preload_sleep: Option<Duration>,
        preload_fail: bool,
        calls: AtomicUsize,
        paths: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl MtLookup for FakeLookup {
        async fn lookup(
            &self,
            mt_path: &str,
            _contig: &str,
            _pos: i32,
            _r: &str,
            _a: &str,
        ) -> Result<Option<MtVariantRow>, AppError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.paths.lock().unwrap().push(mt_path.to_string());
            if let Some(d) = self.sleep {
                tokio::time::sleep(d).await;
            }
            let name = mt_path.rsplit('/').next().unwrap();
            if self.fail.contains(name) {
                return Err(AppError::DataTransformError("boom".to_string()));
            }
            Ok(self.rows.get(name).cloned())
        }

        async fn preload(&self, _mt_path: &str) -> Result<(), AppError> {
            if let Some(d) = self.preload_sleep {
                tokio::time::sleep(d).await;
            }
            if self.preload_fail {
                return Err(AppError::DataTransformError("preload boom".to_string()));
            }
            Ok(())
        }
    }

    fn mt_row(entries: Vec<MtPhewasEntry>) -> MtVariantRow {
        MtVariantRow {
            contig: "chr11".to_string(),
            position: 1219991,
            ref_allele: "G".to_string(),
            alt_allele: "T".to_string(),
            n_cols: entries.len(),
            entries,
        }
    }

    fn fake_both() -> FakeLookup {
        let mut random = entry("random_0.5_1e-04_1", -30.0);
        random.category = Some("random_phenotype".to_string());
        let mut fake = FakeLookup::default();
        fake.rows.insert(
            "META_genome_variant.mt".to_string(),
            mt_row(vec![
                entry("RE_481", -107.766),
                entry("1740555", -0.5605),
                MtPhewasEntry { pvalue_raw: f64::NAN, ..entry("untested", 0.0) },
                random,
            ]),
        );
        fake.rows.insert(
            "META_exome_variant.mt".to_string(),
            mt_row(vec![entry("RE_481", -100.0), entry("1740555", -4.0)]),
        );
        fake
    }

    fn service(fake: FakeLookup, timeout: Duration) -> Arc<MtPhewasService> {
        let cfg = MtPhewasConfig {
            lookup_timeout: timeout,
            ..MtPhewasConfig::default()
        };
        Arc::new(MtPhewasService::new(cfg, Arc::new(fake)))
    }

    #[tokio::test]
    async fn service_both_merges_and_caches() {
        let fake = Arc::new(fake_both());
        let svc = MtPhewasService::new(MtPhewasConfig::default(), fake.clone());
        let full = svc
            .full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::Both, false)
            .await
            .unwrap();
        let got: Vec<(&str, &str)> = full
            .rows
            .iter()
            .map(|r| (r.phenotype.as_str(), r.sequencing_type.as_str()))
            .collect();
        assert_eq!(got, vec![("RE_481", "genome"), ("1740555", "exome")]);
        assert_eq!(full.n_cols, Some(4));
        assert_eq!(full.source_tables, vec!["META_genome_variant.mt", "META_exome_variant.mt"]);
        assert!(full.warnings.is_empty());
        assert_eq!(fake.calls.load(Ordering::SeqCst), 2);

        // Second call is served from the response cache.
        svc.full_phewas("chr11-1219991-g-t", AncestryGroup::Meta, SeqSelection::Both, false)
            .await
            .unwrap();
        assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
        // Different params → different key.
        svc.full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::One(SeqType::Genome), false)
            .await
            .unwrap();
        assert_eq!(fake.calls.load(Ordering::SeqCst), 3);
        // Cleared cache → re-read.
        svc.clear_cache();
        svc.full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::Both, false)
            .await
            .unwrap();
        assert_eq!(fake.calls.load(Ordering::SeqCst), 5);

        let one = svc
            .lookup_one("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::Both, "1740555")
            .await
            .unwrap()
            .unwrap();
        assert!((one.pvalue - (-4.0f64).exp()).abs() < 1e-12);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn service_partial_failure_returns_warnings_uncached() {
        let mut fake = fake_both();
        fake.fail.insert("META_exome_variant.mt".to_string());
        let fake = Arc::new(fake);
        let svc = MtPhewasService::new(MtPhewasConfig::default(), fake.clone());
        let full = svc
            .full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::Both, false)
            .await
            .unwrap();
        assert_eq!(full.rows.len(), 2);
        assert_eq!(full.warnings.len(), 1);
        assert!(full.warnings[0].starts_with("META_exome_variant.mt"));
        svc.full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::Both, false)
            .await
            .unwrap();
        assert_eq!(fake.calls.load(Ordering::SeqCst), 4, "partial results are not cached");
    }

    #[tokio::test]
    async fn service_all_failed_is_error() {
        let mut fake = fake_both();
        fake.fail.insert("META_genome_variant.mt".to_string());
        let svc = service(fake, Duration::from_secs(5));
        let err = svc
            .full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::One(SeqType::Genome), false)
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::DataTransformError(_)));
    }

    #[tokio::test]
    async fn service_absent_variant_is_empty() {
        let svc = service(FakeLookup::default(), Duration::from_secs(5));
        let full = svc
            .full_phewas("chr1-907928-G-C", AncestryGroup::Meta, SeqSelection::Both, false)
            .await
            .unwrap();
        assert!(full.rows.is_empty());
        assert!(full.source_tables.is_empty());
        assert_eq!(full.n_cols, None);
    }

    #[tokio::test]
    async fn service_rejects_disabled_ancestry_before_any_lookup() {
        let fake = Arc::new(FakeLookup::default());
        let svc = MtPhewasService::new(MtPhewasConfig::default(), fake.clone());
        let err = svc
            .full_phewas("chr11-1219991-G-T", AncestryGroup::Eur, SeqSelection::Both, false)
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::BadRequest(ref m) if m.contains("meta")));
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
    }

    const SLOW_GENOME: &str = "chr11-1219991-G-T";

    async fn timeout_err(svc: &MtPhewasService) -> AppError {
        svc.full_phewas(SLOW_GENOME, AncestryGroup::Meta, SeqSelection::One(SeqType::Genome), false)
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn timeout_is_504_after_failed_preload() {
        let fake = FakeLookup {
            sleep: Some(Duration::from_millis(500)),
            preload_fail: true,
            ..fake_both()
        };
        let svc = service(fake, Duration::from_millis(20));
        svc.clone().preload_all().await;
        // Repeatedly: a failed preload must not cause a permanent 503.
        for _ in 0..2 {
            assert!(matches!(timeout_err(&svc).await, AppError::Timeout(_)));
        }
    }

    #[tokio::test]
    async fn timeout_is_503_while_preload_in_progress() {
        let fake = FakeLookup {
            sleep: Some(Duration::from_millis(500)),
            preload_sleep: Some(Duration::from_millis(300)),
            ..fake_both()
        };
        let svc = service(fake, Duration::from_millis(20));
        let preload = tokio::spawn(Arc::clone(&svc).preload_all());
        tokio::task::yield_now().await;
        assert!(matches!(
            timeout_err(&svc).await,
            AppError::Unavailable { retry_after_secs: Some(2), .. }
        ));
        preload.await.unwrap();
        assert!(matches!(timeout_err(&svc).await, AppError::Timeout(_)));
    }

    #[tokio::test]
    async fn timeout_is_504_once_on_demand_open_finished() {
        // Never preloaded, open finishes quickly but the read is slow → 504.
        let fake = FakeLookup {
            sleep: Some(Duration::from_millis(500)),
            ..fake_both()
        };
        let svc = service(fake, Duration::from_millis(50));
        assert!(matches!(timeout_err(&svc).await, AppError::Timeout(_)));
    }

    #[tokio::test]
    async fn lookup_error_settles_open_state() {
        let mut fake = fake_both();
        fake.fail.insert("META_genome_variant.mt".to_string());
        fake.preload_sleep = Some(Duration::from_secs(5));
        let svc = service(fake, Duration::from_secs(1));
        assert!(timeout_err(&svc).await.to_string().contains("boom"));
        assert!(svc.is_settled(&svc.cfg.mt_path(AncestryGroup::Meta, SeqType::Genome)));
    }

    // ---- HTTP handler (first oneshot test in the repo) ----

    fn test_state(mt: Arc<MtPhewasService>) -> Arc<AppState> {
        let assets: Arc<RwLock<Option<AnalysisAssets>>> = Arc::new(RwLock::new(None));
        Arc::new(AppState {
            metadata: Arc::new(RwLock::new(Vec::new())),
            gene_queries: crate::gene_queries::GeneQueryEngine::new(Arc::clone(&assets)),
            assets,
            clickhouse: clickhouse::Client::default(),
            hail_client: genohype_core::genomic::HailClient::new(1),
            api_cache: moka::future::Cache::builder().max_capacity(10).build(),
            data_version: None,
            mt_phewas: mt,
        })
    }

    fn app(mt: Arc<MtPhewasService>) -> Router {
        // Register next to the fast route to prove the paths do not conflict.
        Router::new()
            .route(
                "/api/variants/associations/phewas/:variant_id",
                get(crate::variants::phewas::get_phewas_by_variant),
            )
            .route(
                "/api/variants/associations/phewas/:variant_id/full",
                get(get_phewas_full_by_variant),
            )
            .with_state(test_state(mt))
    }

    async fn call(app: Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let resp = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, headers, json)
    }

    #[tokio::test]
    async fn handler_200_shape() {
        let svc = service(fake_both(), Duration::from_secs(5));
        let (status, headers, json) = call(
            app(svc),
            "/api/variants/associations/phewas/chr11-1219991-G-T/full?ancestry_group=META&sequencing_type=exomes_and_genomes",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=86400");
        assert_eq!(json["storage_source"], "hail_mt");
        let data = json["data"].as_array().unwrap();
        assert_eq!(json["count"].as_u64().unwrap() as usize, data.len());
        assert_eq!(json["total_tested"], 2);
        assert_eq!(json["n_cols"], 4);
        assert!(json.get("warnings").is_none());
        let first = &data[0];
        assert_eq!(first["phenotype"], "RE_481");
        assert_eq!(first["ancestry"], "meta");
        assert_eq!(first["sequencing_type"], "genome");
        assert_eq!(first["ref"], "G");
        assert_eq!(first["locus"]["contig"], "chr11");
        assert!(first["neg_log10_p"].as_f64().unwrap() > 46.0);
        assert_eq!(first["hq_pheno"], true);
        for k in ["n", "n_pops", "hq_exp_ac", "af_cases", "af_controls", "q", "pvalue_het", "beta", "se", "af"] {
            assert!(first.get(k).is_some(), "missing {k}");
        }
    }

    #[tokio::test]
    async fn handler_defaults_and_absent_variant() {
        let svc = service(FakeLookup::default(), Duration::from_secs(5));
        let (status, _, json) =
            call(app(svc), "/api/variants/associations/phewas/chr2-100-A-C/full").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["count"], 0);
        assert_eq!(json["source_tables"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn handler_bad_input_400() {
        let svc = service(fake_both(), Duration::from_secs(5));
        for uri in [
            "/api/variants/associations/phewas/chr11-1219991-G-T/full?ancestry_group=..%2Fx",
            "/api/variants/associations/phewas/chr11-1219991-G-T/full?ancestry_group=eur",
            "/api/variants/associations/phewas/chr11-1219991-G-T/full?sequencing_type=rna",
            "/api/variants/associations/phewas/not-a-variant/full",
        ] {
            let (status, _, json) = call(app(svc.clone()), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert!(json["error"].is_string());
        }
    }

    #[tokio::test]
    async fn handler_timeout_504_when_warm() {
        let fake = FakeLookup {
            sleep: Some(Duration::from_millis(500)),
            ..fake_both()
        };
        let svc = service(fake, Duration::from_millis(20));
        svc.clone().preload_all().await; // settles META genome/exome
        let (status, headers, _) = call(
            app(svc),
            "/api/variants/associations/phewas/chr11-1219991-G-T/full?sequencing_type=genome",
        )
        .await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn handler_timeout_503_while_loading() {
        // Never attempted before: the first request starts the open, which is
        // still in flight when the lookup times out.
        let fake = FakeLookup {
            sleep: Some(Duration::from_millis(500)),
            preload_sleep: Some(Duration::from_secs(5)),
            ..fake_both()
        };
        let svc = service(fake, Duration::from_millis(20));
        let (status, headers, _) = call(
            app(svc),
            "/api/variants/associations/phewas/chr11-1219991-G-T/full?sequencing_type=genome",
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers[header::RETRY_AFTER], "2");
    }

    #[tokio::test]
    async fn handler_partial_failure_no_store_with_warnings() {
        let mut fake = fake_both();
        fake.fail.insert("META_exome_variant.mt".to_string());
        let svc = service(fake, Duration::from_secs(5));
        let (status, headers, json) =
            call(app(svc), "/api/variants/associations/phewas/chr11-1219991-G-T/full").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(json["warnings"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn handler_placeholder_is_503() {
        let svc = Arc::new(MtPhewasService::new(
            MtPhewasConfig::default(),
            Arc::new(UnavailableMtLookup),
        ));
        let (status, headers, _) =
            call(app(svc), "/api/variants/associations/phewas/chr11-1219991-G-T/full").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(headers.get(header::RETRY_AFTER).is_none());
    }

    // ---- live GCS (run: cargo test mt_live -- --ignored --nocapture) ----

    fn live_service() -> Arc<MtPhewasService> {
        Arc::new(MtPhewasService::new(
            MtPhewasConfig::default(),
            Arc::new(GenohypeMtLookup::new()),
        ))
    }

    fn close(a: f64, b: f64, rel: f64) -> bool {
        ((a - b) / b).abs() < rel
    }

    #[tokio::test]
    #[ignore = "reads gs://aou_results; needs GCS credentials"]
    async fn mt_live_meta_genome_chr11_1219991() {
        let svc = live_service();
        let t = std::time::Instant::now();
        let full = svc
            .full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::One(SeqType::Genome), false)
            .await
            .unwrap();
        eprintln!("genome cold: {:.2}s, {} rows", t.elapsed().as_secs_f64(), full.rows.len());
        assert_eq!(full.rows.len(), 3555);
        assert_eq!(full.n_cols, Some(3600));
        assert_eq!(full.source_tables, vec!["META_genome_variant.mt"]);
        let get = |p: &str| full.rows.iter().find(|r| r.phenotype == p).unwrap_or_else(|| panic!("{p}"));
        assert!(close(get("RE_481").pvalue, 1.5769e-47, 1e-3), "{}", get("RE_481").pvalue);
        assert!(close(get("L01EX").pvalue, 7.1304e-10, 1e-3), "{}", get("L01EX").pvalue);
        assert!(close(get("1740555").pvalue, (-0.5605f64).exp(), 1e-3), "{}", get("1740555").pvalue);
        assert_eq!(full.rows.iter().filter(|r| !r.hq_pheno).count(), 5);
        assert!(full.rows.iter().all(|r| r.sequencing_type == "genome" && r.ancestry == "meta"));
        assert_eq!(full.rows[0].phenotype, "RE_481");

        // `both`: genome-only variant → exome miss, no warning.
        svc.clear_cache();
        let t = std::time::Instant::now();
        let both = svc
            .full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::Both, false)
            .await
            .unwrap();
        eprintln!("both (genome warm, exome cold): {:.2}s", t.elapsed().as_secs_f64());
        assert_eq!(both.rows.len(), 3555);
        assert_eq!(both.source_tables, vec!["META_genome_variant.mt"]);
        assert!(both.warnings.is_empty(), "{:?}", both.warnings);

        // Single-association MT fallback path (served from the cached full result).
        let one = svc
            .lookup_one("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::Both, "1740555")
            .await
            .unwrap()
            .unwrap();
        assert!(close(one.pvalue, 0.571, 1e-2), "{}", one.pvalue);
        let basic = one.to_basic();
        assert_eq!(basic.phenotype, "1740555");
        assert_eq!(basic.sequencing_type, "genome");

        // Warm repeat via a fresh key (exome + genome handles already open).
        svc.clear_cache();
        let t = std::time::Instant::now();
        svc.full_phewas("chr11-1219991-G-T", AncestryGroup::Meta, SeqSelection::Both, false)
            .await
            .unwrap();
        eprintln!("both warm (cache cleared): {:.2}s", t.elapsed().as_secs_f64());
    }
}
