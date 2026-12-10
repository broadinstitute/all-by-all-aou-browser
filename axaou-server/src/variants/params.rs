//! Shared normalisation of `ancestry_group` / `sequencing_type` query parameters.
//!
//! ClickHouse `significant_variants` stores lowercase ancestry codes
//! (`afr|amr|eas|eur|mid|sas|meta`) and singular sequencing types (`exome|genome`)
//! (see genohype `cli/src/ingest/manhattan.rs`, which ingests
//! `{exome,genome}_significant.parquet` with `seq_type` in `["exome", "genome"]`).
//! The frontend sends plural forms (`exomes|genomes|exomes_and_genomes`); both are
//! accepted here.

use crate::error::AppError;
use crate::models::AncestryGroup;

/// Parse an ancestry group (case-insensitive). Unknown values are a 400.
///
/// This is a whitelist: the result is the only thing ever used to build storage
/// paths, so request input cannot form an arbitrary path.
pub fn parse_ancestry(value: &str) -> Result<AncestryGroup, AppError> {
    AncestryGroup::from_dir_name(value.trim()).ok_or_else(|| {
        AppError::BadRequest(format!(
            "Invalid ancestry_group '{}'. Expected one of afr, amr, eas, eur, mid, sas, meta",
            value
        ))
    })
}

/// A single sequencing type, as stored in ClickHouse and used in MT file names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SeqType {
    Genome,
    Exome,
}

impl SeqType {
    /// ClickHouse `sequencing_type` value and MatrixTable file-name component.
    pub fn as_str(&self) -> &'static str {
        match self {
            SeqType::Genome => "genome",
            SeqType::Exome => "exome",
        }
    }

    /// Parse a single sequencing type (`genome|genomes|exome|exomes`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "genome" | "genomes" => Some(SeqType::Genome),
            "exome" | "exomes" => Some(SeqType::Exome),
            _ => None,
        }
    }
}

/// A requested sequencing type: one of the two, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SeqSelection {
    One(SeqType),
    Both,
}

impl SeqSelection {
    /// Accepts `genome|genomes|exome|exomes|both|exomes_and_genomes|genomes_and_exomes`
    /// (case-insensitive). Anything else is a 400.
    pub fn parse(value: &str) -> Result<Self, AppError> {
        if let Some(seq) = SeqType::parse(value) {
            return Ok(SeqSelection::One(seq));
        }
        match value.trim().to_ascii_lowercase().as_str() {
            "both" | "exomes_and_genomes" | "genomes_and_exomes" => Ok(SeqSelection::Both),
            _ => Err(AppError::BadRequest(format!(
                "Invalid sequencing_type '{}'. Expected genome, exome or both \
                 (also accepted: genomes, exomes, exomes_and_genomes)",
                value
            ))),
        }
    }

    /// Sequencing types to read, genome first.
    pub fn seq_types(&self) -> Vec<SeqType> {
        match self {
            SeqSelection::One(s) => vec![*s],
            SeqSelection::Both => vec![SeqType::Genome, SeqType::Exome],
        }
    }

    /// Stable string for cache keys.
    pub fn key(&self) -> &'static str {
        match self {
            SeqSelection::One(s) => s.as_str(),
            SeqSelection::Both => "both",
        }
    }
}

/// Treat missing and blank query values the same.
fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// Optional `significant_variants` filters (Decision 1). `None` = no filter.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClickhouseVariantFilter {
    /// Lowercase ancestry code, e.g. `meta`.
    pub ancestry: Option<String>,
    /// `exome` or `genome`; `None` also for `both`/`exomes_and_genomes`.
    pub sequencing_type: Option<&'static str>,
}

impl ClickhouseVariantFilter {
    /// Build from raw query params. Absent/blank params do not filter.
    pub fn from_params(
        ancestry_group: Option<&str>,
        sequencing_type: Option<&str>,
    ) -> Result<Self, AppError> {
        let ancestry = non_blank(ancestry_group)
            .map(parse_ancestry)
            .transpose()?
            .map(|a| a.to_string());
        let sequencing_type = match non_blank(sequencing_type).map(SeqSelection::parse).transpose()? {
            Some(SeqSelection::One(s)) => Some(s.as_str()),
            Some(SeqSelection::Both) | None => None,
        };
        Ok(Self {
            ancestry,
            sequencing_type,
        })
    }

    /// Extra `AND ...` SQL for the active filters; bind with [`Self::bind`].
    pub fn sql(&self) -> String {
        let mut s = String::new();
        if self.ancestry.is_some() {
            s.push_str(" AND ancestry = ?");
        }
        if self.sequencing_type.is_some() {
            s.push_str(" AND sequencing_type = ?");
        }
        s
    }

    /// Bind the values for [`Self::sql`], in the same order.
    pub fn bind(&self, mut query: clickhouse::query::Query) -> clickhouse::query::Query {
        if let Some(a) = &self.ancestry {
            query = query.bind(a.as_str());
        }
        if let Some(s) = self.sequencing_type {
            query = query.bind(s);
        }
        query
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestry_whitelist() {
        assert_eq!(parse_ancestry("META").unwrap(), AncestryGroup::Meta);
        assert_eq!(parse_ancestry(" eur ").unwrap(), AncestryGroup::Eur);
        assert!(matches!(parse_ancestry("../x"), Err(AppError::BadRequest(_))));
        assert!(matches!(parse_ancestry("meta/../x"), Err(AppError::BadRequest(_))));
        assert!(matches!(parse_ancestry(""), Err(AppError::BadRequest(_))));
    }

    #[test]
    fn seq_normalisation() {
        assert_eq!(SeqSelection::parse("genomes").unwrap(), SeqSelection::One(SeqType::Genome));
        assert_eq!(SeqSelection::parse("Genome").unwrap(), SeqSelection::One(SeqType::Genome));
        assert_eq!(SeqSelection::parse("exomes").unwrap(), SeqSelection::One(SeqType::Exome));
        assert_eq!(SeqSelection::parse("exome").unwrap(), SeqSelection::One(SeqType::Exome));
        assert_eq!(SeqSelection::parse("both").unwrap(), SeqSelection::Both);
        assert_eq!(SeqSelection::parse("exomes_and_genomes").unwrap(), SeqSelection::Both);
        assert!(matches!(SeqSelection::parse("rna"), Err(AppError::BadRequest(_))));
        assert_eq!(SeqSelection::Both.seq_types(), vec![SeqType::Genome, SeqType::Exome]);
    }

    #[test]
    fn clickhouse_filter_absent_is_no_filter() {
        let f = ClickhouseVariantFilter::from_params(None, None).unwrap();
        assert_eq!(f, ClickhouseVariantFilter::default());
        assert_eq!(f.sql(), "");
        let f = ClickhouseVariantFilter::from_params(Some(""), Some("  ")).unwrap();
        assert_eq!(f.sql(), "");
    }

    #[test]
    fn clickhouse_filter_normalises_values() {
        let f = ClickhouseVariantFilter::from_params(Some("META"), Some("genomes")).unwrap();
        assert_eq!(f.ancestry.as_deref(), Some("meta"));
        assert_eq!(f.sequencing_type, Some("genome"));
        assert_eq!(f.sql(), " AND ancestry = ? AND sequencing_type = ?");

        let f = ClickhouseVariantFilter::from_params(Some("eur"), Some("exomes_and_genomes")).unwrap();
        assert_eq!(f.ancestry.as_deref(), Some("eur"));
        assert_eq!(f.sequencing_type, None);
        assert_eq!(f.sql(), " AND ancestry = ?");

        let f = ClickhouseVariantFilter::from_params(None, Some("exome")).unwrap();
        assert_eq!(f.sql(), " AND sequencing_type = ?");
        assert_eq!(f.sequencing_type, Some("exome"));
    }

    #[test]
    fn clickhouse_filter_rejects_unknown() {
        assert!(matches!(
            ClickhouseVariantFilter::from_params(Some("xyz"), None),
            Err(AppError::BadRequest(_))
        ));
        assert!(matches!(
            ClickhouseVariantFilter::from_params(None, Some("rna")),
            Err(AppError::BadRequest(_))
        ));
    }
}
