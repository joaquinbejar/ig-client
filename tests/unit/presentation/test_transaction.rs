use chrono::Utc;
use ig_client::error::AppError;
use ig_client::presentation::account::AccountTransaction;
use ig_client::presentation::transaction::{
    StoreTransaction, TransactionList, parse_transaction_amount,
};

fn sample_tx(
    currency: &str,
    profit_and_loss: &str,
    transaction_type: &str,
    date_utc: &str,
) -> AccountTransaction {
    AccountTransaction {
        date: "2024-01-15".to_string(),
        date_utc: date_utc.to_string(),
        open_date_utc: "2024-01-15T09:00:00".to_string(),
        instrument_name: "GOLD".to_string(),
        period: "JAN-24".to_string(),
        profit_and_loss: profit_and_loss.to_string(),
        transaction_type: transaction_type.to_string(),
        reference: "REF123".to_string(),
        open_level: "1800.0".to_string(),
        close_level: "1850.0".to_string(),
        size: "1.0".to_string(),
        currency: currency.to_string(),
        cash_transaction: false,
    }
}

#[test]
fn test_store_transaction_default() {
    let transaction = StoreTransaction::default();

    assert_eq!(transaction.underlying, None);
    assert_eq!(transaction.strike, None);
    assert_eq!(transaction.option_type, None);
    assert_eq!(transaction.expiry, None);
    assert_eq!(transaction.transaction_type, "");
    assert_eq!(transaction.amount, 0.0);
    assert_eq!(transaction.currency, "");
    assert_eq!(transaction.pnl_eur, None);
    assert_eq!(transaction.reference, "");
    assert!(!transaction.is_fee);
    assert_eq!(transaction.raw_json, "");
}

#[test]
fn test_store_transaction_clone_and_partial_eq() {
    let transaction = StoreTransaction {
        deal_date: Utc::now(),
        underlying: Some("GOLD".to_string()),
        strike: Some(1800.0),
        option_type: Some("CALL".to_string()),
        expiry: None,
        transaction_type: "DEAL".to_string(),
        amount: 100.50,
        currency: "EUR".to_string(),
        pnl_eur: Some(100.50),
        reference: "REF123".to_string(),
        is_fee: false,
        raw_json: "{}".to_string(),
    };

    let cloned = transaction.clone();
    assert_eq!(transaction, cloned);
}

#[test]
fn test_store_transaction_serialization() {
    let transaction = StoreTransaction {
        deal_date: Utc::now(),
        underlying: Some("US500".to_string()),
        strike: None,
        option_type: None,
        expiry: None,
        transaction_type: "DEAL".to_string(),
        amount: -50.25,
        currency: "GBP".to_string(),
        pnl_eur: None,
        reference: "REF456".to_string(),
        is_fee: false,
        raw_json: r#"{"test":"data"}"#.to_string(),
    };

    let json = serde_json::to_string(&transaction).expect("serialize");
    let deserialized: StoreTransaction = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(transaction, deserialized);
}

#[test]
fn test_store_transaction_eur_and_gbp_currency_preservation() {
    let eur =
        StoreTransaction::try_from(sample_tx("EUR", "E100.50", "DEAL", "2024-01-15T10:30:00"))
            .expect("valid EUR");
    assert_eq!(eur.amount, 100.50);
    assert_eq!(eur.currency, "EUR");
    assert_eq!(eur.pnl_eur, Some(100.50));
    assert!(!eur.is_fee);

    // GBP must preserve native amount and currency and NEVER populate pnl_eur.
    let gbp_prefix =
        StoreTransaction::try_from(sample_tx("GBP", "£12.50", "DEAL", "2024-01-15T10:30:00"))
            .expect("valid GBP with pound prefix");
    assert_eq!(gbp_prefix.amount, 12.50);
    assert_eq!(gbp_prefix.currency, "GBP");
    assert_eq!(gbp_prefix.pnl_eur, None);

    let gbp_plain =
        StoreTransaction::try_from(sample_tx("GBP", "12.50", "DEAL", "2024-01-15T10:30:00"))
            .expect("valid plain GBP");
    assert_eq!(gbp_plain.amount, 12.50);
    assert_eq!(gbp_plain.currency, "GBP");
    assert_eq!(gbp_plain.pnl_eur, None);

    // Negative sign before and after currency symbol.
    let gbp_neg_after =
        StoreTransaction::try_from(sample_tx("GBP", "£-500.00", "WITH", "2024-01-15T10:30:00"))
            .expect("valid £-500.00");
    assert_eq!(gbp_neg_after.amount, -500.00);
    assert_eq!(gbp_neg_after.pnl_eur, None);
    assert!(!gbp_neg_after.is_fee);

    let gbp_neg_before =
        StoreTransaction::try_from(sample_tx("GBP", "-£500.00", "WITH", "2024-01-15T10:30:00"))
            .expect("valid -£500.00");
    assert_eq!(gbp_neg_before.amount, -500.00);
    assert!(!gbp_neg_before.is_fee);
}

#[test]
fn test_store_transaction_with_fee_classification_and_commas() {
    let fee = StoreTransaction::try_from(sample_tx("EUR", "E0.50", "WITH", "2024-01-15T10:30:00"))
        .expect("valid EUR fee");
    assert!(fee.is_fee);

    let at_threshold =
        StoreTransaction::try_from(sample_tx("EUR", "E1.00", "WITH", "2024-01-15T10:30:00"))
            .expect("at threshold");
    assert!(!at_threshold.is_fee);

    let with_commas =
        StoreTransaction::try_from(sample_tx("EUR", "E1,234.56", "DEAL", "2024-01-15T10:30:00"))
            .expect("valid thousands comma");
    assert_eq!(with_commas.amount, 1234.56);
    assert_eq!(with_commas.pnl_eur, Some(1234.56));
}

#[test]
fn test_store_transaction_rejects_invalid_amounts_and_dates() {
    for bad in [
        "",
        "   ",
        "abc",
        "£",
        "--12.50",
        "++12.50",
        "+-12.50",
        "-+12.50",
        "E--0.50",
        "E++0.50",
        "E+-0.50",
        "E-+0.50",
        "+£-12.50",
        "-£+12.50",
        "-£-12.50",
        "+£+12.50",
        "12,50",
        "€1.234,56",
        "NaN",
        "inf",
    ] {
        assert!(
            matches!(
                parse_transaction_amount(bad, "REF"),
                Err(AppError::InvalidInput(_))
            ),
            "expected error for amount '{bad}'"
        );
    }

    // Duplicate/conflicting signs must also fail through StoreTransaction::try_from.
    assert!(matches!(
        StoreTransaction::try_from(sample_tx("E", "E--0.50", "WITH", "2024-01-15T10:30:00")),
        Err(AppError::InvalidInput(_))
    ));
    assert!(matches!(
        StoreTransaction::try_from(sample_tx("£", "+£-12.50", "WITH", "2024-01-15T10:30:00")),
        Err(AppError::InvalidInput(_))
    ));

    // Valid negative amounts retain their sign and GBP never populates pnl_eur.
    let valid_eur_neg =
        StoreTransaction::try_from(sample_tx("E", "E-0.50", "WITH", "2024-01-15T10:30:00"))
            .expect("valid E-0.50");
    assert_eq!(valid_eur_neg.amount, -0.50);
    assert_eq!(valid_eur_neg.currency, "EUR");
    assert_eq!(valid_eur_neg.pnl_eur, Some(-0.50));
    assert!(valid_eur_neg.is_fee);

    let valid_gbp_neg =
        StoreTransaction::try_from(sample_tx("£", "-£12.50", "DEAL", "2024-01-15T10:30:00"))
            .expect("valid -£12.50");
    assert_eq!(valid_gbp_neg.amount, -12.50);
    assert_eq!(valid_gbp_neg.currency, "GBP");
    assert_eq!(valid_gbp_neg.pnl_eur, None);
    assert!(!valid_gbp_neg.is_fee);

    // Invalid amount on WITH must fail instead of silently becoming 0.0 / is_fee=true.
    assert!(matches!(
        StoreTransaction::try_from(sample_tx("EUR", "not-a-num", "WITH", "2024-01-15T10:30:00")),
        Err(AppError::InvalidInput(_))
    ));

    // Invalid dateUtc must fail instead of substituting Utc::now().
    assert!(matches!(
        StoreTransaction::try_from(sample_tx("EUR", "E10.00", "DEAL", "not-a-date")),
        Err(AppError::InvalidInput(_))
    ));
}

#[test]
fn test_transaction_list_try_from_and_as_ref() {
    let transactions = vec![
        sample_tx("EUR", "E100.00", "DEAL", "2024-01-15T10:30:00"),
        sample_tx("GBP", "-£50.00", "DEAL", "2024-01-16T10:30:00"),
    ];

    let tx_list = TransactionList::try_from(&transactions).expect("valid batch");
    let slice: &[StoreTransaction] = tx_list.as_ref();
    assert_eq!(slice.len(), 2);
    assert_eq!(slice[0].pnl_eur, Some(100.0));
    assert_eq!(slice[1].pnl_eur, None);
    assert_eq!(slice[1].amount, -50.0);
}

#[test]
fn test_store_transaction_normalizes_ig_currency_symbols() {
    // IG `history/transactions` commonly sends "E" / "€" for EUR, "£" for GBP,
    // and "$" for USD.
    let eur_e =
        StoreTransaction::try_from(sample_tx("E", "E100.50", "DEAL", "2024-01-15T10:30:00"))
            .expect("IG 'E' currency normalizes to EUR");
    assert_eq!(eur_e.currency, "EUR");
    assert_eq!(eur_e.amount, 100.50);
    assert_eq!(eur_e.pnl_eur, Some(100.50));
    assert!(!eur_e.is_fee);

    let eur_fee =
        StoreTransaction::try_from(sample_tx("E", "E-0.50", "WITH", "2024-01-15T10:30:00"))
            .expect("IG 'E' WITH below threshold is classified as fee");
    assert_eq!(eur_fee.currency, "EUR");
    assert_eq!(eur_fee.pnl_eur, Some(-0.50));
    assert!(eur_fee.is_fee);

    let eur_sym =
        StoreTransaction::try_from(sample_tx("€", "€0.25", "WITH", "2024-01-15T10:30:00"))
            .expect("IG '€' currency normalizes to EUR");
    assert_eq!(eur_sym.currency, "EUR");
    assert_eq!(eur_sym.pnl_eur, Some(0.25));
    assert!(eur_sym.is_fee);

    let gbp_sym =
        StoreTransaction::try_from(sample_tx("£", "£-500.00", "WITH", "2024-01-15T10:30:00"))
            .expect("IG '£' currency normalizes to GBP");
    assert_eq!(gbp_sym.currency, "GBP");
    assert_eq!(gbp_sym.amount, -500.00);
    assert_eq!(gbp_sym.pnl_eur, None);
    assert!(!gbp_sym.is_fee);

    let usd_sym =
        StoreTransaction::try_from(sample_tx("$", "$42.10", "DEAL", "2024-01-15T10:30:00"))
            .expect("IG '$' currency normalizes to USD");
    assert_eq!(usd_sym.currency, "USD");
    assert_eq!(usd_sym.amount, 42.10);
    assert_eq!(usd_sym.pnl_eur, None);
}
