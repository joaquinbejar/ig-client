use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use tracing::{debug, warn};

/// Parses a market's update timestamp into UTC without inventing an offset for
/// naive local times.
///
/// Order of preference:
/// 1. `update_time_utc` (explicit UTC field from IG): accepts RFC 3339 or naive
///    ISO date-times (`YYYY-MM-DDTHH:MM:SS[.fff]` / `YYYY/MM/DD HH:MM:SS`) as
///    UTC. Time-only strings (`HH:MM:SS`) without a date return `None`.
/// 2. `update_time` (account-local field): accepted **only** when it carries an
///    explicit timezone offset (RFC 3339) or is an epoch-millisecond integer.
///    Naive local timestamps without an offset return `None`.
#[must_use]
pub fn parse_market_update_time_utc(
    epic: &str,
    update_time_utc: Option<&str>,
    update_time: Option<&str>,
) -> Option<DateTime<Utc>> {
    if let Some(raw_utc) = update_time_utc.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(parsed) = parse_explicit_utc_str(raw_utc) {
            return Some(parsed);
        }
        if is_time_only(raw_utc) {
            debug!(
                epic,
                field = "updateTimeUTC",
                value = raw_utc,
                "time-only updateTimeUTC lacks date; storing NULL"
            );
        } else {
            warn!(
                epic,
                field = "updateTimeUTC",
                value = raw_utc,
                "malformed updateTimeUTC; ignoring"
            );
        }
    }

    if let Some(raw_local) = update_time.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(parsed) = DateTime::parse_from_rfc3339(raw_local) {
            return Some(parsed.with_timezone(&Utc));
        }
        if let Ok(ms) = raw_local.parse::<i64>() {
            return DateTime::from_timestamp_millis(ms);
        }
        if !is_time_only(raw_local) && !is_naive_datetime(raw_local) {
            warn!(
                epic,
                field = "updateTime",
                value = raw_local,
                "malformed updateTime; storing NULL"
            );
        }
    }

    None
}

fn parse_explicit_utc_str(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(s) {
        return Some(parsed.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y/%m/%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(naive.and_utc());
        }
    }
    if let Ok(ms) = s.parse::<i64>() {
        return DateTime::from_timestamp_millis(ms);
    }
    None
}

fn is_time_only(s: &str) -> bool {
    chrono::NaiveTime::parse_from_str(s, "%H:%M:%S").is_ok()
        || chrono::NaiveTime::parse_from_str(s, "%H:%M:%S%.f").is_ok()
}

fn is_naive_datetime(s: &str) -> bool {
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y/%m/%d %H:%M:%S",
    ] {
        if NaiveDateTime::parse_from_str(s, fmt).is_ok() {
            return true;
        }
    }
    false
}

/// Represents a market hierarchy node in the database
/// This structure is optimized for PostgreSQL storage with proper indexing
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MarketHierarchyNode {
    /// Unique identifier for the node
    pub id: String,
    /// Human-readable name of the node
    pub name: String,
    /// Parent node ID (NULL for root nodes)
    pub parent_id: Option<String>,
    /// Exchange name (e.g., "IG")
    pub exchange: String,
    /// Depth level in the hierarchy (0 for root nodes)
    pub level: i32,
    /// Full path from root to this node (e.g., "/Indices/Europe/Germany")
    pub path: String,
    /// Timestamp when this record was created
    pub created_at: DateTime<Utc>,
    /// Timestamp when this record was last updated
    pub updated_at: DateTime<Utc>,
}

/// Represents a market instrument in the database
/// This structure is optimized for PostgreSQL storage with proper indexing
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MarketInstrument {
    /// Unique identifier for the market (epic)
    pub epic: String,
    /// Human-readable name of the instrument
    pub instrument_name: String,
    /// Type of the instrument (e.g., "SHARES", "INDICES", "CURRENCIES")
    pub instrument_type: String,
    /// Node ID where this instrument belongs
    pub node_id: String,
    /// Exchange name (e.g., "IG")
    pub exchange: String,
    /// Expiry date of the instrument (empty string for perpetual instruments)
    pub expiry: String,
    /// Upper price limit for the market
    pub high_limit_price: Option<f64>,
    /// Lower price limit for the market
    pub low_limit_price: Option<f64>,
    /// Current status of the market
    pub market_status: String,
    /// Net change in price since previous close
    pub net_change: Option<f64>,
    /// Percentage change in price since previous close
    pub percentage_change: Option<f64>,
    /// Time of the last price update
    pub update_time: Option<String>,
    /// Time of the last price update in UTC
    pub update_time_utc: Option<DateTime<Utc>>,
    /// Current bid price
    pub bid: Option<f64>,
    /// Current offer/ask price
    pub offer: Option<f64>,
    /// Timestamp when this record was created
    pub created_at: DateTime<Utc>,
    /// Timestamp when this record was last updated
    pub updated_at: DateTime<Utc>,
}

impl MarketInstrument {
    /// Checks if the current financial instrument is a call option.
    ///
    /// A call option is a financial derivative that gives the holder the right (but not the obligation)
    /// to buy an underlying asset at a specified price within a specified time period. This method checks
    /// whether the instrument represented by this instance is a call option by inspecting the `instrument_name`
    /// field.
    ///
    /// # Returns
    ///
    /// * `true` if the instrument's name contains the substring `"CALL"`, indicating it is a call option.
    /// * `false` otherwise.
    ///
    pub fn is_call(&self) -> bool {
        self.instrument_name.contains("CALL")
    }

    /// Checks if the financial instrument is a "PUT" option.
    ///
    /// This method examines the `instrument_name` field of the struct to determine
    /// if it contains the substring "PUT". If the substring is found, the method
    /// returns `true`, indicating that the instrument is categorized as a "PUT" option.
    /// Otherwise, it returns `false`.
    ///
    /// # Returns
    /// * `true` - If `instrument_name` contains the substring "PUT".
    /// * `false` - If `instrument_name` does not contain the substring "PUT".
    ///
    pub fn is_put(&self) -> bool {
        self.instrument_name.contains("PUT")
    }
}

impl MarketHierarchyNode {
    /// Creates a new MarketHierarchyNode
    pub fn new(
        id: String,
        name: String,
        parent_id: Option<String>,
        exchange: String,
        level: i32,
        path: String,
    ) -> Self {
        let now = Utc::now();
        Self {
            id,
            name,
            parent_id,
            exchange,
            level,
            path,
            created_at: now,
            updated_at: now,
        }
    }

    /// Builds the full path for a node based on its parent path
    pub fn build_path(parent_path: Option<&str>, node_name: &str) -> String {
        match parent_path {
            Some(parent) if !parent.is_empty() => format!("{parent}/{node_name}"),
            _ => format!("/{node_name}"),
        }
    }
}

impl MarketInstrument {
    /// Creates a new MarketInstrument
    pub fn new(
        epic: String,
        instrument_name: String,
        instrument_type: String,
        node_id: String,
        exchange: String,
    ) -> Self {
        let now = Utc::now();
        Self {
            epic,
            instrument_name,
            instrument_type,
            node_id,
            exchange,
            expiry: String::new(),
            high_limit_price: None,
            low_limit_price: None,
            market_status: String::new(),
            net_change: None,
            percentage_change: None,
            update_time: None,
            update_time_utc: None,
            bid: None,
            offer: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Parses `update_time_utc` from `self.update_time` when not already set.
    ///
    /// Never assumes a naive local timestamp without an offset is UTC.
    pub fn parse_update_time_utc(&mut self) {
        if self.update_time_utc.is_none() {
            self.update_time_utc =
                parse_market_update_time_utc(&self.epic, None, self.update_time.as_deref());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_path() {
        assert_eq!(MarketHierarchyNode::build_path(None, "Root"), "/Root");
        assert_eq!(
            MarketHierarchyNode::build_path(Some("/Root"), "Child"),
            "/Root/Child"
        );
        assert_eq!(
            MarketHierarchyNode::build_path(Some("/Root/Child"), "Grandchild"),
            "/Root/Child/Grandchild"
        );
    }

    #[test]
    fn test_parse_market_update_time_utc_prefers_utc_and_never_invents_offset() {
        let midnight = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
            .expect("valid")
            .with_timezone(&Utc);

        assert_eq!(
            parse_market_update_time_utc(
                "EP",
                Some("2024-01-01T00:00:00Z"),
                Some("2024-01-01T01:00:00")
            ),
            Some(midnight)
        );
        assert_eq!(
            parse_market_update_time_utc("EP", Some("2024-01-01T00:00:00"), None),
            Some(midnight)
        );
        assert_eq!(
            parse_market_update_time_utc("EP", None, Some("2024-01-01T01:00:00")),
            None
        );
        assert_eq!(
            parse_market_update_time_utc("EP", None, Some("2024-01-01T01:00:00+01:00")),
            Some(midnight)
        );
        assert_eq!(parse_market_update_time_utc("EP", Some(""), Some("")), None);
        assert_eq!(
            parse_market_update_time_utc("EP", Some("19:18:41"), Some("20:18:41")),
            None
        );
        assert_eq!(
            parse_market_update_time_utc("EP", Some("not-a-date"), Some("also-bad")),
            None
        );
    }

    #[test]
    fn test_market_hierarchy_node_creation() {
        let node = MarketHierarchyNode::new(
            "test_id".to_string(),
            "Test Node".to_string(),
            Some("parent_id".to_string()),
            "IG".to_string(),
            1,
            "/Test Node".to_string(),
        );

        assert_eq!(node.id, "test_id");
        assert_eq!(node.name, "Test Node");
        assert_eq!(node.parent_id, Some("parent_id".to_string()));
        assert_eq!(node.exchange, "IG");
        assert_eq!(node.level, 1);
        assert_eq!(node.path, "/Test Node");
    }

    #[test]
    fn test_market_instrument_creation() {
        let mut instrument = MarketInstrument::new(
            "IX.D.DAX.DAILY.IP".to_string(),
            "Germany 40".to_string(),
            "INDICES".to_string(),
            "node_123".to_string(),
            "IG".to_string(),
        );

        assert_eq!(instrument.epic, "IX.D.DAX.DAILY.IP");
        assert_eq!(instrument.instrument_name, "Germany 40");
        assert_eq!(instrument.instrument_type, "INDICES");
        assert_eq!(instrument.node_id, "node_123");
        assert_eq!(instrument.exchange, "IG");

        // Test update_time_utc parsing
        instrument.update_time = Some("2023-12-01T10:30:00Z".to_string());
        instrument.parse_update_time_utc();
        assert!(instrument.update_time_utc.is_some());
    }
}
