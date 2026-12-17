use crate::error::AppError;
use crate::presentation::account::AccountTransaction;
use crate::utils::parsing::{ParsedOptionInfo, parse_instrument_name};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, Utc, Weekday};
use pretty_simple_display::{DebugPretty, DisplaySimple};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// Absolute P&L magnitude, in EUR, below which a `WITH` (withdrawal / adjustment)
/// transaction is classified as a fee rather than a realised trade result.
///
/// Restricted to EUR-denominated transactions (where `pnl_eur` is `Some`).
const FEE_THRESHOLD_EUR: f64 = 1.0;

/// Parses an IG `profitAndLoss` string (e.g. `"E12.50"`, `"-£500.00"`,
/// `"£-500.00"`, `"1,234.56"`, `"-$42.10"`) into a finite `f64`.
///
/// Recognises leading/trailing signs around common IG currency symbols (`E`,
/// `€`, `£`, `$`, `A$`, `C$`, `S$`) and removes thousands commas. Rejects
/// empty, malformed, ambiguous, or non-finite values instead of silently
/// defaulting to `0.0`.
///
/// # Errors
/// Returns [`AppError::InvalidInput`] naming `reference` and the invalid value.
pub fn parse_transaction_amount(raw: &str, reference: &str) -> Result<f64, AppError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "transaction {reference}: empty profitAndLoss amount"
        )));
    }

    let (has_sign_before, neg_before, rest) = if let Some(stripped) = s.strip_prefix('-') {
        (true, true, stripped.trim_start())
    } else if let Some(stripped) = s.strip_prefix('+') {
        (true, false, stripped.trim_start())
    } else {
        (false, false, s)
    };

    // Strip recognised IG currency prefix markers (ordered longest-first).
    let rest = rest
        .strip_prefix("A$")
        .or_else(|| rest.strip_prefix("C$"))
        .or_else(|| rest.strip_prefix("S$"))
        .or_else(|| rest.strip_prefix("US$"))
        .or_else(|| rest.strip_prefix('€'))
        .or_else(|| rest.strip_prefix('£'))
        .or_else(|| rest.strip_prefix('$'))
        .or_else(|| rest.strip_prefix('E'))
        .unwrap_or(rest)
        .trim_start();

    let (neg_after, num_part) = if let Some(stripped) = rest.strip_prefix('-') {
        if has_sign_before {
            return Err(AppError::InvalidInput(format!(
                "transaction {reference}: duplicate or conflicting signs in profitAndLoss '{raw}'"
            )));
        }
        (true, stripped.trim_start())
    } else if let Some(stripped) = rest.strip_prefix('+') {
        if has_sign_before {
            return Err(AppError::InvalidInput(format!(
                "transaction {reference}: duplicate or conflicting signs in profitAndLoss '{raw}'"
            )));
        }
        (false, stripped.trim_start())
    } else {
        (false, rest)
    };

    if num_part.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "transaction {reference}: missing digits in profitAndLoss '{raw}'"
        )));
    }
    if num_part.starts_with('-') || num_part.starts_with('+') {
        return Err(AppError::InvalidInput(format!(
            "transaction {reference}: duplicate or conflicting signs in profitAndLoss '{raw}'"
        )));
    }

    // Validate comma grouping when commas are present (must be thousands
    // separators `###,###` in the integer part only, never commas after a
    // decimal point such as European `€1.234,56` or `12,50`).
    if num_part.contains(',') {
        let (int_part, frac_part) = match num_part.split_once('.') {
            Some((int_p, frac_p)) => (int_p, Some(frac_p)),
            None => (num_part, None),
        };
        if frac_part.is_some_and(|f| f.contains(',') || f.contains('.')) {
            return Err(AppError::InvalidInput(format!(
                "transaction {reference}: ambiguous separators in profitAndLoss '{raw}'"
            )));
        }
        let groups: Vec<&str> = int_part.split(',').collect();
        let valid_groups = groups.first().is_some_and(|g| {
            !g.is_empty() && g.len() <= 3 && g.chars().all(|c| c.is_ascii_digit())
        }) && groups
            .iter()
            .skip(1)
            .all(|g| g.len() == 3 && g.chars().all(|c| c.is_ascii_digit()));
        if !valid_groups {
            return Err(AppError::InvalidInput(format!(
                "transaction {reference}: ambiguous separators in profitAndLoss '{raw}'"
            )));
        }
    }

    let cleaned = num_part.replace(',', "");
    let magnitude = cleaned.parse::<f64>().map_err(|_| {
        AppError::InvalidInput(format!(
            "transaction {reference}: invalid profitAndLoss '{raw}'"
        ))
    })?;
    if !magnitude.is_finite() {
        return Err(AppError::InvalidInput(format!(
            "transaction {reference}: non-finite profitAndLoss '{raw}'"
        )));
    }

    let signed = if neg_before || neg_after {
        -magnitude
    } else {
        magnitude
    };
    Ok(signed)
}

/// Normalizes an IG transaction `currency` field into an uppercase ISO-4217
/// code. IG's `history/transactions` endpoint commonly emits short symbols
/// (`"E"` / `"€"` for euros, `"£"` for pounds, `"$"` for US dollars) rather
/// than ISO codes.
fn normalize_transaction_currency(raw: &str) -> String {
    match raw.trim() {
        "E" | "e" | "€" => "EUR".to_string(),
        "£" => "GBP".to_string(),
        "$" | "US$" => "USD".to_string(),
        "A$" => "AUD".to_string(),
        "C$" => "CAD".to_string(),
        "S$" => "SGD".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

/// Represents a processed transaction from IG Markets with parsed fields
#[derive(DebugPretty, DisplaySimple, Serialize, Deserialize, PartialEq, Clone, Default)]
pub struct StoreTransaction {
    /// Date and time when the transaction was executed
    pub deal_date: DateTime<Utc>,
    /// Underlying asset or instrument (e.g., "GOLD", "US500")
    pub underlying: Option<String>,
    /// Strike price for options
    pub strike: Option<f64>,
    /// Type of option ("CALL" or "PUT")
    pub option_type: Option<String>,
    /// Expiration date for options
    pub expiry: Option<NaiveDate>,
    /// Type of transaction (e.g., "DEAL", "WITH")
    pub transaction_type: String,
    /// Native signed profit and loss amount in [`Self::currency`]
    pub amount: f64,
    /// ISO currency code reported by IG (e.g., `"EUR"`, `"GBP"`)
    pub currency: String,
    /// Profit and loss in EUR; `Some(amount)` only when [`Self::currency`] is `"EUR"`
    /// (or populated via an explicit caller conversion), never a raw non-EUR value.
    pub pnl_eur: Option<f64>,
    /// Unique reference for the transaction
    pub reference: String,
    /// Whether this transaction is a fee
    pub is_fee: bool,
    /// Original JSON string of the transaction
    pub raw_json: String,
}

impl TryFrom<AccountTransaction> for StoreTransaction {
    type Error = AppError;

    fn try_from(raw: AccountTransaction) -> Result<Self, Self::Error> {
        Self::try_from(&raw)
    }
}

impl TryFrom<&AccountTransaction> for StoreTransaction {
    type Error = AppError;

    fn try_from(raw: &AccountTransaction) -> Result<Self, Self::Error> {
        fn parse_period(period: &str) -> Option<NaiveDate> {
            // For format "DD-MON-YY"
            if let Some((day_str, rest)) = period.split_once('-')
                && let Some((mon_str, year_str)) = rest.split_once('-')
            {
                // Try to parse the day
                if let Ok(day) = day_str.parse::<u32>() {
                    let month = chrono::Month::from_str(mon_str).ok()?;
                    let year = 2000 + year_str.parse::<i32>().ok()?;

                    // Return the exact date
                    return NaiveDate::from_ymd_opt(year, month.number_from_month(), day);
                }
            }

            // For format "MON-YY"
            if let Some((mon_str, year_str)) = period.split_once('-') {
                let month = chrono::Month::from_str(mon_str).ok()?;
                let year = 2000 + year_str.parse::<i32>().ok()?;

                // Get the first day of the month
                let first_of_month = NaiveDate::from_ymd_opt(year, month.number_from_month(), 1)?;

                // Get the first day of the previous month
                let prev_month = if month.number_from_month() == 1 {
                    // If January, go to December of previous year
                    NaiveDate::from_ymd_opt(year - 1, 12, 1)?
                } else {
                    // Otherwise, just go to previous month
                    NaiveDate::from_ymd_opt(year, month.number_from_month() - 1, 1)?
                };

                // Find the last day of the previous month
                let last_day_of_prev_month = if prev_month.month() == 12 {
                    // December has 31 days
                    NaiveDate::from_ymd_opt(prev_month.year(), 12, 31)?
                } else {
                    // For other months, the last day is one day before the first of current month
                    first_of_month - Duration::days(1)
                };

                // Calculate how many days to go back to find the last Wednesday
                let days_back = (last_day_of_prev_month.weekday().num_days_from_monday() + 7
                    - Weekday::Wed.num_days_from_monday())
                    % 7;

                // Get the last Wednesday
                return Some(last_day_of_prev_month - Duration::days(days_back as i64));
            }

            None
        }

        let deal_date = NaiveDateTime::parse_from_str(&raw.date_utc, "%Y-%m-%dT%H:%M:%S")
            .map(|naive| naive.and_utc())
            .or_else(|_| {
                DateTime::parse_from_rfc3339(&raw.date_utc).map(|dt| dt.with_timezone(&Utc))
            })
            .map_err(|_| {
                AppError::InvalidInput(format!(
                    "transaction {}: invalid dateUtc '{}'",
                    raw.reference, raw.date_utc
                ))
            })?;

        let amount = parse_transaction_amount(&raw.profit_and_loss, &raw.reference)?;
        let currency = normalize_transaction_currency(&raw.currency);
        if currency.is_empty() {
            return Err(AppError::InvalidInput(format!(
                "transaction {}: empty currency",
                raw.reference
            )));
        }

        let pnl_eur = if currency == "EUR" {
            Some(amount)
        } else {
            None
        };

        let instrument_info: ParsedOptionInfo = parse_instrument_name(&raw.instrument_name);
        let underlying = Some(instrument_info.asset_name);
        let strike = match instrument_info {
            ParsedOptionInfo {
                strike: Some(s), ..
            } => Some(s.parse::<f64>().ok()).flatten(),
            _ => None,
        };
        let option_type = instrument_info.option_type;
        let expiry = parse_period(&raw.period);

        let is_fee = raw.transaction_type == "WITH"
            && pnl_eur.is_some_and(|eur| eur.abs() < FEE_THRESHOLD_EUR);

        Ok(StoreTransaction {
            deal_date,
            underlying,
            strike,
            option_type,
            expiry,
            transaction_type: raw.transaction_type.clone(),
            amount,
            currency,
            pnl_eur,
            reference: raw.reference.clone(),
            is_fee,
            raw_json: raw.to_string(),
        })
    }
}

/// Collection of processed transactions from IG Markets
///
/// This struct is a wrapper around a vector of `StoreTransaction` objects
/// and provides convenient methods for accessing and converting transaction data.
pub struct TransactionList(pub Vec<StoreTransaction>);

impl TransactionList {
    /// Converts a slice of [`AccountTransaction`] rows into a [`TransactionList`],
    /// returning an error if any transaction has an invalid date, currency, or
    /// amount.
    ///
    /// # Errors
    /// Returns [`AppError::InvalidInput`] on the first invalid transaction.
    pub fn try_from_vec(raws: &[AccountTransaction]) -> Result<Self, AppError> {
        let mut out = Vec::with_capacity(raws.len());
        for raw in raws {
            out.push(StoreTransaction::try_from(raw)?);
        }
        Ok(Self(out))
    }
}

impl AsRef<[StoreTransaction]> for TransactionList {
    fn as_ref(&self) -> &[StoreTransaction] {
        &self.0[..]
    }
}

impl TryFrom<&Vec<AccountTransaction>> for TransactionList {
    type Error = AppError;

    fn try_from(raw: &Vec<AccountTransaction>) -> Result<Self, Self::Error> {
        Self::try_from_vec(raw)
    }
}

impl TryFrom<&[AccountTransaction]> for TransactionList {
    type Error = AppError;

    fn try_from(raw: &[AccountTransaction]) -> Result<Self, Self::Error> {
        Self::try_from_vec(raw)
    }
}
