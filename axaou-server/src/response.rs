//! Response wrapper types for API endpoints
//!
//! These types provide consistent response envelopes that match
//! the frontend's expected `LookupResult<T>` interface.

use serde::Serialize;

/// Standard response envelope that wraps list data.
///
/// Matches the frontend's `LookupResult<T>` TypeScript interface:
/// ```typescript
/// interface LookupResult<T> {
///   count: number
///   data: T[]
///   storage_source: string
///   time: number
/// }
/// ```
#[derive(Debug, Serialize)]
pub struct LookupResult<T> {
    /// The data payload
    pub data: Vec<T>,
    /// Number of items returned
    pub count: usize,
    /// Source of the data (e.g., "clickhouse")
    pub storage_source: String,
    /// Query execution time in seconds
    pub time: f64,
    /// Number of phenotypes tested (full PheWAS only; omitted elsewhere)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tested: Option<usize>,
    /// Number of columns in the source MatrixTable (full PheWAS only)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n_cols: Option<usize>,
    /// Source tables that contributed rows (full PheWAS only)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_tables: Option<Vec<String>>,
    /// Non-fatal problems, e.g. one of two sources failed (full PheWAS only)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
}

impl<T> LookupResult<T> {
    /// Create a new LookupResult with the given data and execution time.
    ///
    /// # Arguments
    /// * `data` - The vector of results
    /// * `time` - Query execution time in seconds
    pub fn new(data: Vec<T>, time: f64) -> Self {
        Self {
            count: data.len(),
            data,
            storage_source: "clickhouse".to_string(),
            time,
            total_tested: None,
            n_cols: None,
            source_tables: None,
            warnings: None,
        }
    }

    /// Create a LookupResult from an iterator with execution time.
    pub fn from_iter<I: IntoIterator<Item = T>>(iter: I, time: f64) -> Self {
        let data: Vec<T> = iter.into_iter().collect();
        Self::new(data, time)
    }

    /// Create a LookupResult with a specific storage source
    pub fn with_source(data: Vec<T>, time: f64, source: &str) -> Self {
        Self {
            count: data.len(),
            data,
            storage_source: source.to_string(),
            time,
            total_tested: None,
            n_cols: None,
            source_tables: None,
            warnings: None,
        }
    }
}

/// Helper trait for measuring query execution time
pub struct QueryTimer {
    start: std::time::Instant,
}

impl QueryTimer {
    /// Start a new timer
    pub fn start() -> Self {
        Self {
            start: std::time::Instant::now(),
        }
    }

    /// Get elapsed time in seconds
    pub fn elapsed(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lookup_result_new() {
        let data = vec![1, 2, 3];
        let result = LookupResult::new(data, 0.123);

        assert_eq!(result.count, 3);
        assert_eq!(result.data, vec![1, 2, 3]);
        assert_eq!(result.storage_source, "clickhouse");
        assert!((result.time - 0.123).abs() < 0.001);
    }

    #[test]
    fn test_lookup_result_serializes_without_optional_fields() {
        let result = LookupResult::with_source(vec![1], 0.5, "clickhouse");
        let json = serde_json::to_string(&result).unwrap();
        assert_eq!(
            json,
            r#"{"data":[1],"count":1,"storage_source":"clickhouse","time":0.5}"#
        );
    }

    #[test]
    fn test_lookup_result_empty() {
        let data: Vec<String> = vec![];
        let result = LookupResult::new(data, 0.0);

        assert_eq!(result.count, 0);
        assert!(result.data.is_empty());
    }
}
