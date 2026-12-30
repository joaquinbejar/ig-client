use crate::presentation::instrument::InstrumentType;
use crate::presentation::market::MarketState;
use crate::presentation::order::Status;
use pretty_simple_display::{DebugPretty, DisplaySimple};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use tracing::warn;

/// Structure to represent the parsed option information from an instrument name
#[derive(DebugPretty, DisplaySimple, Clone, Serialize, Deserialize, PartialEq)]
pub struct ParsedOptionInfo {
    /// Name of the underlying asset (e.g., "US Tech 100")
    pub asset_name: String,
    /// Strike price of the option (e.g., "19200")
    pub strike: Option<String>,
    /// Type of the option: CALL or PUT
    pub option_type: Option<String>,
}

/// Structure to represent the parsed market data with additional information
#[derive(DebugPretty, DisplaySimple, Clone, Serialize, Deserialize)]
pub struct ParsedMarketData {
    /// Unique identifier for the market (EPIC code)
    pub epic: String,
    /// Full name of the financial instrument
    pub instrument_name: String,
    /// Expiry date of the instrument (if applicable)
    pub expiry: String,
    /// Name of the underlying asset
    pub asset_name: String,
    /// Strike price for options
    pub strike: Option<String>,
    /// Type of option (e.g., 'CALL' or 'PUT')
    pub option_type: Option<String>,
}

impl ParsedMarketData {
    /// Checks if the current financial instrument is a call option.
    ///
    /// A call option is a financial derivative that gives the holder the right (but not the obligation)
    /// to buy an underlying asset at a specified price within a specified time period. This method checks
    /// whether the instrument is a call option by inspecting the already-parsed `option_type` field.
    ///
    /// # Returns
    ///
    /// * `true` if the parsed `option_type` is exactly `"CALL"`, indicating it is a call option.
    /// * `false` otherwise.
    ///
    #[must_use]
    #[inline]
    pub fn is_call(&self) -> bool {
        self.option_type.as_deref() == Some("CALL")
    }

    /// Checks if the financial instrument is a "PUT" option.
    ///
    /// This method inspects the already-parsed `option_type` field rather than
    /// re-scanning the instrument name, so it stays in sync with the parser.
    ///
    /// # Returns
    /// * `true` - If the parsed `option_type` is exactly `"PUT"`.
    /// * `false` - Otherwise.
    ///
    #[must_use]
    #[inline]
    pub fn is_put(&self) -> bool {
        self.option_type.as_deref() == Some("PUT")
    }
}

/// Normalize text by removing accents and standardizing names
///
/// This function converts accented characters to their non-accented equivalents
/// and standardizes certain names (e.g., "Japan" in different languages)
pub fn normalize_text(text: &str) -> String {
    // Special case for Japan in Spanish
    if text.contains("Japón") {
        return text.replace("Japón", "Japan");
    }

    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' => result.push('a'),
            'é' | 'è' | 'ë' | 'ê' => result.push('e'),
            'í' | 'ì' | 'ï' | 'î' => result.push('i'),
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => result.push('o'),
            'ú' | 'ù' | 'ü' | 'û' => result.push('u'),
            'ñ' => result.push('n'),
            'ç' => result.push('c'),
            'Á' | 'À' | 'Ä' | 'Â' | 'Ã' => result.push('A'),
            'É' | 'È' | 'Ë' | 'Ê' => result.push('E'),
            'Í' | 'Ì' | 'Ï' | 'Î' => result.push('I'),
            'Ó' | 'Ò' | 'Ö' | 'Ô' | 'Õ' => result.push('O'),
            'Ú' | 'Ù' | 'Ü' | 'Û' => result.push('U'),
            'Ñ' => result.push('N'),
            'Ç' => result.push('C'),
            _ => result.push(c),
        }
    }
    result
}

/// Parse the instrument name to extract asset name, strike price, and option type
///
/// # Examples
///
/// ```
/// use ig_client::utils::parsing::parse_instrument_name;
///
/// let info = parse_instrument_name("US Tech 100 19200 CALL ($1)");
/// assert_eq!(info.asset_name, "US Tech 100");
/// assert_eq!(info.strike, Some("19200".to_string()));
/// assert_eq!(info.option_type, Some("CALL".to_string()));
///
/// let info = parse_instrument_name("Germany 40");
/// assert_eq!(info.asset_name, "Germany 40");
/// assert_eq!(info.strike, None);
/// assert_eq!(info.option_type, None);
/// ```
pub fn parse_instrument_name(instrument_name: &str) -> ParsedOptionInfo {
    // Create regex patterns for different instrument name formats
    // Lazy initialization of regex patterns
    lazy_static::lazy_static! {
        // Pattern for standard options like "US Tech 100 19200 CALL ($1)".
        // The strike group accepts an optional decimal part, so this pattern
        // already covers decimal strikes like "Volatility Index 10.5 PUT ($1)".
        static ref OPTION_PATTERN: Regex = Regex::new(r"^(.*?)\s+(\d+(?:\.\d+)?)\s+((?i:CALL|PUT))(?:\s+\(.*?\))?$").expect("valid option regex");

        // Pattern for options with no space between parenthesis and strike like "Weekly Germany 40 (Wed)27500 PUT"
        static ref SPECIAL_OPTION_PATTERN: Regex = Regex::new(r"^(.*?)\s+\(([^)]+)\)(\d+)\s+((?i:CALL|PUT))(?:\s+\(.*?\))?$").expect("valid special option regex");

        // Pattern for options with incomplete parenthesis like "Weekly USDJPY 12950 CALL (Y100"
        static ref INCOMPLETE_PAREN_PATTERN: Regex = Regex::new(r"^(.*?)\s+(\d+(?:\.\d+)?)\s+((?i:CALL|PUT))\s+\([^)]*$").expect("valid incomplete paren regex");

        // Pattern for other instruments that don't follow the option pattern
        static ref GENERIC_PATTERN: Regex = Regex::new(r"^(.*?)(?:\s+\(.*?\))?$").expect("valid generic regex");

        // Pattern to clean up asset names
        static ref DAILY_WEEKLY_PATTERN: Regex = Regex::new(r"^(Daily|Weekly)\s+(.*?)$").expect("valid daily/weekly regex");
        static ref END_OF_MONTH_PATTERN: Regex = Regex::new(r"^(End of Month)\s+(.*?)$").expect("valid end-of-month regex");
        static ref QUARTERLY_PATTERN: Regex = Regex::new(r"^(Quarterly)\s+(.*?)$").expect("valid quarterly regex");
        static ref MONTHLY_PATTERN: Regex = Regex::new(r"^(Monthly)\s+(.*?)$").expect("valid monthly regex");
        static ref SUFFIX_PATTERN: Regex = Regex::new(r"^(.*?)\s+\(.*?\)$").expect("valid suffix regex");
    }

    // Helper function to clean up asset names
    fn clean_asset_name(asset_name: &str) -> String {
        // First normalize the text to remove accents
        let normalized_name = normalize_text(asset_name);

        // Remove prefixes like "Daily", "Weekly", etc.
        let asset_name = if let Some(captures) = DAILY_WEEKLY_PATTERN.captures(&normalized_name) {
            captures.get(2).map_or("", |m| m.as_str()).trim()
        } else if let Some(captures) = END_OF_MONTH_PATTERN.captures(&normalized_name) {
            captures.get(2).map_or("", |m| m.as_str()).trim()
        } else if let Some(captures) = QUARTERLY_PATTERN.captures(&normalized_name) {
            captures.get(2).map_or("", |m| m.as_str()).trim()
        } else if let Some(captures) = MONTHLY_PATTERN.captures(&normalized_name) {
            captures.get(2).map_or("", |m| m.as_str()).trim()
        } else {
            &normalized_name
        };

        // Remove suffixes like "(End of Month)", etc.
        let asset_name = if let Some(captures) = SUFFIX_PATTERN.captures(asset_name) {
            captures.get(1).map_or("", |m| m.as_str()).trim()
        } else {
            asset_name
        };

        asset_name.to_string()
    }

    if let Some(captures) = OPTION_PATTERN.captures(instrument_name) {
        // This is an option with strike and type
        let asset_name = captures.get(1).map_or("", |m| m.as_str()).trim();
        ParsedOptionInfo {
            asset_name: clean_asset_name(asset_name),
            strike: captures.get(2).map(|m| m.as_str().to_string()),
            option_type: captures.get(3).map(|m| m.as_str().to_uppercase()),
        }
    } else if let Some(captures) = SPECIAL_OPTION_PATTERN.captures(instrument_name) {
        // This is a special case like "Weekly Germany 40 (Wed)27500 PUT"
        let base_name = captures.get(1).map_or("", |m| m.as_str()).trim();
        ParsedOptionInfo {
            asset_name: clean_asset_name(base_name),
            strike: captures.get(3).map(|m| m.as_str().to_string()),
            option_type: captures.get(4).map(|m| m.as_str().to_uppercase()),
        }
    } else if let Some(captures) = INCOMPLETE_PAREN_PATTERN.captures(instrument_name) {
        // This is a case with incomplete parenthesis like "Weekly USDJPY 12950 CALL (Y100"
        let asset_name = captures.get(1).map_or("", |m| m.as_str()).trim();
        ParsedOptionInfo {
            asset_name: clean_asset_name(asset_name),
            strike: captures.get(2).map(|m| m.as_str().to_string()),
            option_type: captures.get(3).map(|m| m.as_str().to_uppercase()),
        }
    } else if let Some(captures) = GENERIC_PATTERN.captures(instrument_name) {
        // This is a generic instrument without strike or type
        let asset_name = captures.get(1).map_or("", |m| m.as_str()).trim();
        ParsedOptionInfo {
            asset_name: clean_asset_name(asset_name),
            strike: None,
            option_type: None,
        }
    } else {
        // Fallback for any other format
        warn!("Could not parse instrument name: {}", instrument_name);
        ParsedOptionInfo {
            asset_name: instrument_name.to_string(),
            strike: None,
            option_type: None,
        }
    }
}

/// Helper function to deserialize null values as empty vectors
pub fn deserialize_null_as_empty_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// Deserialize a string that may be `null`; `null` becomes an empty string.
///
/// Pair with `#[serde(default)]` so an absent key also yields `""`.
pub fn deserialize_null_as_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let opt: Option<String> = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// Deserialize a list leniently: an item that fails to decode is skipped
/// (and logged) instead of failing the whole list. `null` yields an empty list.
pub fn deserialize_vec_skip_invalid<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let raw: Option<Vec<serde_json::Value>> = Option::deserialize(deserializer)?;
    let mut out = Vec::new();
    for value in raw.unwrap_or_default() {
        match serde_json::from_value::<T>(value) {
            Ok(item) => out.push(item),
            Err(err) => warn!("skipping list item that failed to deserialize: {err}"),
        }
    }
    Ok(out)
}

/// Helper function to deserialize a nullable status field
/// When the status is null in the JSON, we default to Open status
pub fn deserialize_nullable_status<'de, D>(deserializer: D) -> Result<Status, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or(Status::Open))
}

/// Lenient decoders for IG market blocks (`market` in `GET /positions`,
/// `marketData` in `GET /workingorders`).
///
/// IG sends some of these fields as `null`, omits them, or sends an integral
/// float where an integer is documented. One odd field must not make the whole
/// response undecodable, so each helper below maps `null` (and, paired with
/// `#[serde(default)]`, an absent key) to a documented default, accepts a
/// numeric string, and logs a warning before falling back to the default for
/// a value of any other shape. They rely on `serde_json::Value`, so they are
/// meant for self-describing formats (JSON).
fn lenient_value<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<serde_json::Value>::deserialize(deserializer)
}

/// `f64` from a number or a finite numeric string; `null`, absent or anything
/// else (including `"NaN"` / `"inf"`) is `0.0`.
pub(crate) fn deserialize_lenient_f64<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match lenient_value(deserializer)? {
        None | Some(serde_json::Value::Null) => 0.0,
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(serde_json::Value::String(s)) => match s.trim().parse::<f64>() {
            Ok(v) if v.is_finite() => v,
            _ => {
                warn!("non-numeric value {s:?} for a numeric market field; decoding as 0.0");
                0.0
            }
        },
        Some(other) => {
            warn!("unexpected value {other} for a numeric market field; decoding as 0.0");
            0.0
        }
    })
}

/// An integral, finite float inside the exactly representable range as `i64`.
fn integral_f64_to_i64(f: f64) -> Option<i64> {
    const MAX_EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
    if f.is_finite() && f.trunc() == f && f.abs() <= MAX_EXACT {
        Some(f as i64)
    } else {
        None
    }
}

/// Converts a JSON value to an integer: integers as is, integral floats
/// (`1.0`) and integer strings accepted, anything else is `None`.
fn lenient_i64_from_value(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().and_then(integral_f64_to_i64)),
        serde_json::Value::String(s) => {
            let t = s.trim();
            t.parse::<i64>()
                .ok()
                .or_else(|| t.parse::<f64>().ok().and_then(integral_f64_to_i64))
        }
        _ => None,
    }
}

fn deserialize_lenient_i64_or<'de, D>(deserializer: D, default: i64) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match lenient_value(deserializer)? {
        None | Some(serde_json::Value::Null) => default,
        Some(value) => lenient_i64_from_value(&value).unwrap_or_else(|| {
            warn!("unexpected value {value} for an integer market field; decoding as {default}");
            default
        }),
    })
}

/// `i64` from an integer, an integral float (`1.0`) or an integer string;
/// `null`, absent or anything else is `0`.
pub(crate) fn deserialize_lenient_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_lenient_i64_or(deserializer, 0)
}

/// Like [`deserialize_lenient_i64`] but `null`, absent or anything else is `1`,
/// the neutral value for a multiplying factor such as `scalingFactor`.
pub(crate) fn deserialize_lenient_scaling_factor<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_lenient_i64_or(deserializer, default_scaling_factor())
}

/// Default for an absent `scalingFactor`: `1`.
pub(crate) const fn default_scaling_factor() -> i64 {
    1
}

/// `bool` from a boolean or a `"true"` / `"false"` string (any case);
/// `null`, absent or anything else is `false`.
pub(crate) fn deserialize_lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match lenient_value(deserializer)? {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => b,
        Some(serde_json::Value::String(s)) if s.trim().eq_ignore_ascii_case("true") => true,
        Some(serde_json::Value::String(s)) if s.trim().eq_ignore_ascii_case("false") => false,
        Some(other) => {
            warn!("unexpected value {other} for a boolean field; decoding as false");
            false
        }
    })
}

/// `String` from a string or a number (its JSON text); `null`, absent or
/// anything else is `""`.
pub(crate) fn deserialize_lenient_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match lenient_value(deserializer)? {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s,
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(other) => {
            warn!("unexpected value {other} for a text field; decoding as an empty string");
            String::new()
        }
    })
}

/// [`MarketState`] from its IG name; `null`, absent, an unknown name or
/// anything else is [`MarketState::Offline`] (the type's `Default`), so a
/// market whose status cannot be read is never reported as tradeable.
pub(crate) fn deserialize_lenient_market_state<'de, D>(
    deserializer: D,
) -> Result<MarketState, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match lenient_value(deserializer)? {
        None | Some(serde_json::Value::Null) => MarketState::default(),
        Some(value) => serde_json::from_value::<MarketState>(value.clone()).unwrap_or_else(|_| {
            warn!("unknown marketStatus {value}; decoding as OFFLINE");
            MarketState::default()
        }),
    })
}

/// [`InstrumentType`] from its IG name; `null`, absent, an unknown name or
/// anything else is [`InstrumentType::Unknown`].
pub(crate) fn deserialize_lenient_instrument_type<'de, D>(
    deserializer: D,
) -> Result<InstrumentType, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match lenient_value(deserializer)? {
        None | Some(serde_json::Value::Null) => InstrumentType::Unknown,
        Some(value) => {
            serde_json::from_value::<InstrumentType>(value.clone()).unwrap_or_else(|_| {
                warn!("unknown instrumentType {value}; decoding as UNKNOWN");
                InstrumentType::Unknown
            })
        }
    })
}

/// Like [`deserialize_lenient_instrument_type`], with `null` and absent as `None`.
pub(crate) fn deserialize_lenient_instrument_type_opt<'de, D>(
    deserializer: D,
) -> Result<Option<InstrumentType>, D::Error>
where
    D: Deserializer<'de>,
{
    lenient_value(deserializer)?
        .map(|value| deserialize_lenient_instrument_type(value).map_err(serde::de::Error::custom))
        .transpose()
}

/// Default for an absent `instrumentType`: [`InstrumentType::Unknown`].
pub(crate) const fn default_instrument_type() -> InstrumentType {
    InstrumentType::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_instrument_name_standard_option() {
        let info = parse_instrument_name("US Tech 100 19200 CALL ($1)");
        assert_eq!(info.asset_name, "US Tech 100");
        assert_eq!(info.strike, Some("19200".to_string()));
        assert_eq!(info.option_type, Some("CALL".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_mixed_case_option_type() {
        // IG returns some option instrument names with the option type in
        // title case (e.g. Wall Street monthly options); the parser must be
        // case-insensitive and normalize the type to uppercase.
        let info = parse_instrument_name("Wall Street 50000 Call ($1)");
        assert_eq!(info.asset_name, "Wall Street");
        assert_eq!(info.strike, Some("50000".to_string()));
        assert_eq!(info.option_type, Some("CALL".to_string()));

        let info = parse_instrument_name("Wall Street 50000 Put ($1)");
        assert_eq!(info.option_type, Some("PUT".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_decimal_strike() {
        // Proves `OPTION_PATTERN` alone handles decimal strikes; there is no
        // separate decimal-strike pattern.
        let info = parse_instrument_name("Volatility Index 10.5 PUT ($1)");
        assert_eq!(info.asset_name, "Volatility Index");
        assert_eq!(info.strike, Some("10.5".to_string()));
        assert_eq!(info.option_type, Some("PUT".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_decimal_strike_no_suffix() {
        // A decimal strike without a trailing "($1)" suffix is still handled by
        // `OPTION_PATTERN`.
        let info = parse_instrument_name("Volatility Index 10.5 CALL");
        assert_eq!(info.asset_name, "Volatility Index");
        assert_eq!(info.strike, Some("10.5".to_string()));
        assert_eq!(info.option_type, Some("CALL".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_no_option() {
        let info = parse_instrument_name("Germany 40");
        assert_eq!(info.asset_name, "Germany 40");
        assert_eq!(info.strike, None);
        assert_eq!(info.option_type, None);
    }

    fn market_with_option_type(option_type: Option<&str>) -> ParsedMarketData {
        ParsedMarketData {
            epic: "OP.D.OTCSPX3.6910C.IP".to_string(),
            instrument_name: "US 500 6910 CALL ($1)".to_string(),
            expiry: "DEC-25".to_string(),
            asset_name: "US 500".to_string(),
            strike: Some("6910".to_string()),
            option_type: option_type.map(str::to_string),
        }
    }

    #[test]
    fn test_parsed_market_data_is_call_uses_parsed_option_type() {
        let call = market_with_option_type(Some("CALL"));
        assert!(call.is_call());
        assert!(!call.is_put());
    }

    #[test]
    fn test_parsed_market_data_is_put_uses_parsed_option_type() {
        let put = market_with_option_type(Some("PUT"));
        assert!(put.is_put());
        assert!(!put.is_call());
    }

    #[test]
    fn test_parsed_market_data_no_option_type_is_neither() {
        // A non-option instrument has `option_type == None`, so neither
        // predicate fires even though the name might contain other tokens.
        let none = market_with_option_type(None);
        assert!(!none.is_call());
        assert!(!none.is_put());
    }

    #[test]
    fn test_parse_instrument_name_with_parenthesis() {
        let info = parse_instrument_name("US 500 (Mini)");
        assert_eq!(info.asset_name, "US 500");
        assert_eq!(info.strike, None);
        assert_eq!(info.option_type, None);
    }

    #[test]
    fn test_parse_instrument_name_special_format() {
        let info = parse_instrument_name("Weekly Germany 40 (Wed)27500 PUT");
        assert_eq!(info.asset_name, "Germany 40");
        assert_eq!(info.strike, Some("27500".to_string()));
        assert_eq!(info.option_type, Some("PUT".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_daily_prefix() {
        let info = parse_instrument_name("Daily Germany 40 24225 CALL");
        assert_eq!(info.asset_name, "Germany 40");
        assert_eq!(info.strike, Some("24225".to_string()));
        assert_eq!(info.option_type, Some("CALL".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_weekly_prefix() {
        let info = parse_instrument_name("Weekly US Tech 100 19200 CALL");
        assert_eq!(info.asset_name, "US Tech 100");
        assert_eq!(info.strike, Some("19200".to_string()));
        assert_eq!(info.option_type, Some("CALL".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_end_of_month_prefix() {
        let info = parse_instrument_name("End of Month EU Stocks 50 4575 PUT");
        assert_eq!(info.asset_name, "EU Stocks 50");
        assert_eq!(info.strike, Some("4575".to_string()));
        assert_eq!(info.option_type, Some("PUT".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_end_of_month_suffix() {
        let info = parse_instrument_name("US 500 (End of Month) 3200 PUT");
        assert_eq!(info.asset_name, "US 500");
        assert_eq!(info.strike, Some("3200".to_string()));
        assert_eq!(info.option_type, Some("PUT".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_quarterly_prefix() {
        let info = parse_instrument_name("Quarterly GBPUSD 10000 PUT ($1)");
        assert_eq!(info.asset_name, "GBPUSD");
        assert_eq!(info.strike, Some("10000".to_string()));
        assert_eq!(info.option_type, Some("PUT".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_weekly_with_day() {
        let info = parse_instrument_name("Weekly Germany 40 (Mon) 18500 PUT");
        assert_eq!(info.asset_name, "Germany 40");
        assert_eq!(info.strike, Some("18500".to_string()));
        assert_eq!(info.option_type, Some("PUT".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_incomplete_parenthesis() {
        let info = parse_instrument_name("Weekly USDJPY 12950 CALL (Y100");
        assert_eq!(info.asset_name, "USDJPY");
        assert_eq!(info.strike, Some("12950".to_string()));
        assert_eq!(info.option_type, Some("CALL".to_string()));
    }

    #[test]
    fn test_parse_instrument_name_with_accents() {
        let info = parse_instrument_name("Japón 225 18500 CALL");
        assert_eq!(info.asset_name, "Japan 225");
        assert_eq!(info.strike, Some("18500".to_string()));
        assert_eq!(info.option_type, Some("CALL".to_string()));
    }

    #[derive(Deserialize)]
    struct Lenient {
        #[serde(default, deserialize_with = "deserialize_lenient_f64")]
        f: f64,
        #[serde(default, deserialize_with = "deserialize_lenient_i64")]
        i: i64,
        #[serde(
            default = "default_scaling_factor",
            deserialize_with = "deserialize_lenient_scaling_factor"
        )]
        sf: i64,
        #[serde(default, deserialize_with = "deserialize_lenient_bool")]
        b: bool,
        #[serde(default, deserialize_with = "deserialize_lenient_string")]
        s: String,
        #[serde(default, deserialize_with = "deserialize_lenient_market_state")]
        ms: MarketState,
        #[serde(
            default = "default_instrument_type",
            deserialize_with = "deserialize_lenient_instrument_type"
        )]
        it: InstrumentType,
    }

    fn lenient(json: &str) -> Lenient {
        match serde_json::from_str(json) {
            Ok(v) => v,
            Err(e) => panic!("lenient decode failed for {json}: {e}"),
        }
    }

    #[test]
    fn test_lenient_helpers_absent_fields_decode_as_defaults() {
        let v = lenient("{}");
        assert_eq!(v.f, 0.0);
        assert_eq!(v.i, 0);
        assert_eq!(v.sf, 1);
        assert!(!v.b);
        assert_eq!(v.s, "");
        assert_eq!(v.ms, MarketState::Offline);
        assert_eq!(v.it, InstrumentType::Unknown);
    }

    #[test]
    fn test_lenient_helpers_null_fields_decode_as_defaults() {
        let v = lenient(r#"{"f":null,"i":null,"sf":null,"b":null,"s":null,"ms":null,"it":null}"#);
        assert_eq!(v.f, 0.0);
        assert_eq!(v.i, 0);
        assert_eq!(v.sf, 1);
        assert!(!v.b);
        assert_eq!(v.s, "");
        assert_eq!(v.ms, MarketState::Offline);
        assert_eq!(v.it, InstrumentType::Unknown);
    }

    #[test]
    fn test_lenient_helpers_regular_values_decode_unchanged() {
        let v = lenient(
            r#"{"f":1.25,"i":3,"sf":100,"b":true,"s":"12:00:00","ms":"TRADEABLE","it":"OPT_SHARES"}"#,
        );
        assert_eq!(v.f, 1.25);
        assert_eq!(v.i, 3);
        assert_eq!(v.sf, 100);
        assert!(v.b);
        assert_eq!(v.s, "12:00:00");
        assert_eq!(v.ms, MarketState::Tradeable);
        assert_eq!(v.it, InstrumentType::OptShares);
    }

    #[test]
    fn test_lenient_helpers_integral_floats_and_numeric_strings_are_accepted() {
        let v = lenient(r#"{"f":"2.5","i":1.0,"sf":"10","b":"FALSE","s":42}"#);
        assert_eq!(v.f, 2.5);
        assert_eq!(v.i, 1);
        assert_eq!(v.sf, 10);
        assert!(!v.b);
        assert_eq!(v.s, "42");
        let v = lenient(r#"{"i":"5.0","b":"true"}"#);
        assert_eq!(v.i, 5);
        assert!(v.b);
    }

    #[test]
    fn test_lenient_helpers_unexpected_values_decode_as_defaults() {
        let v = lenient(
            r#"{"f":"n/a","i":1.5,"sf":1e300,"b":1,"s":{"x":1},"ms":"NEW_STATUS","it":"NEW_TYPE"}"#,
        );
        assert_eq!(v.f, 0.0);
        assert_eq!(v.i, 0);
        assert_eq!(v.sf, 1);
        assert!(!v.b);
        assert_eq!(v.s, "");
        assert_eq!(v.ms, MarketState::Offline);
        assert_eq!(v.it, InstrumentType::Unknown);
        let v = lenient(r#"{"f":[1],"i":"x","ms":7,"it":true}"#);
        assert_eq!(lenient(r#"{"f":"NaN"}"#).f, 0.0);
        assert_eq!(v.f, 0.0);
        assert_eq!(v.i, 0);
        assert_eq!(v.ms, MarketState::Offline);
        assert_eq!(v.it, InstrumentType::Unknown);
    }
}
