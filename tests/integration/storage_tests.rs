//! Env-gated storage integration tests (issue #41 storage correctness).
//!
//! These tests require a live PostgreSQL and are marked `#[ignore]` so they
//! never run in the default CI matrix. Run them explicitly against a
//! disposable test database:
//!
//! ```bash
//! DATABASE_URL=postgres://user:pass@localhost/ig_test \
//!     cargo test --test integration_tests storage_tests -- --ignored
//! ```
//!
//! Each test skips silently when `DATABASE_URL` is unset.

use ig_client::presentation::instrument::InstrumentType;
use ig_client::presentation::market::{HistoricalPrice, MarketData, MarketNode, PricePoint};
use ig_client::presentation::transaction::StoreTransaction;
use ig_client::storage::historical_prices::{
    get_table_statistics, initialize_historical_prices_table, store_historical_prices,
};
use ig_client::storage::market_database::MarketDatabaseService;
use ig_client::storage::utils::{initialize_ig_options_table, store_transactions};
use sqlx::{PgPool, Row};

/// Returns a pool when `DATABASE_URL` is set, otherwise `None` so the test
/// skips instead of failing on CI machines with no database.
///
/// If `DATABASE_URL` **is** set but the connection fails, this panics rather
/// than returning `None` — a broken DB configuration must surface as a failure
/// when the ignored tests are run with `--ignored`, not silently pass.
async fn test_pool() -> Option<PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("DATABASE_URL is set but the Postgres connection failed");
    Some(pool)
}

fn sample_price(snapshot: &str) -> HistoricalPrice {
    HistoricalPrice {
        snapshot_time: snapshot.to_string(),
        snapshot_time_utc: None,
        open_price: PricePoint {
            bid: Some(1.0),
            ask: Some(1.1),
            last_traded: None,
        },
        high_price: PricePoint {
            bid: Some(2.0),
            ask: Some(2.1),
            last_traded: None,
        },
        low_price: PricePoint {
            bid: Some(0.5),
            ask: Some(0.6),
            last_traded: None,
        },
        close_price: PricePoint {
            bid: Some(1.5),
            ask: Some(1.6),
            last_traded: None,
        },
        last_traded_volume: Some(100),
    }
}

/// Removes any rows for a test epic so the test starts from a clean slate.
async fn delete_epic(pool: &PgPool, epic: &str) {
    let _ = sqlx::query("DELETE FROM historical_prices WHERE epic = $1")
        .bind(epic)
        .execute(pool)
        .await;
}

#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_initialize_historical_prices_table_creates_unique_constraint() {
    let Some(pool) = test_pool().await else {
        return;
    };

    initialize_historical_prices_table(&pool)
        .await
        .expect("table initialization should succeed");

    // The (epic, resolution, snapshot_time) unique constraint must now exist.
    let row = sqlx::query(
        "SELECT COUNT(*) AS n FROM pg_constraint \
         WHERE conname = 'historical_prices_epic_resolution_snapshot_time_key'",
    )
    .fetch_one(&pool)
    .await
    .expect("constraint lookup should succeed");
    let count: i64 = row.get("n");
    assert_eq!(count, 1, "the three-column unique constraint must exist");

    // Re-running initialization must remain idempotent.
    initialize_historical_prices_table(&pool)
        .await
        .expect("re-initialization should be idempotent");
}

#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_initialize_tolerates_orphan_backing_index() {
    let Some(pool) = test_pool().await else {
        return;
    };

    initialize_historical_prices_table(&pool)
        .await
        .expect("baseline initialization should succeed");

    // Reproduce issue #79: an index with the constraint's name exists but no
    // constraint is attached (manually created index, pg_restore, partial
    // migration). `ADD CONSTRAINT ... UNIQUE` then fails with SQLSTATE 42P07
    // ("relation already exists") while trying to create the backing index.
    // All statements run in one transaction so concurrent ignored tests
    // never observe a window without the unique index. `IF EXISTS` on both
    // drops makes the setup idempotent when a prior failed run left the
    // schema in the orphan-index state: dropping the constraint also drops
    // its backing index, and the second drop clears a leftover orphan index.
    let mut tx = pool.begin().await.expect("transaction should start");
    sqlx::query(
        "ALTER TABLE historical_prices \
         DROP CONSTRAINT IF EXISTS historical_prices_epic_resolution_snapshot_time_key",
    )
    .execute(&mut *tx)
    .await
    .expect("dropping the constraint should succeed");
    sqlx::query("DROP INDEX IF EXISTS historical_prices_epic_resolution_snapshot_time_key")
        .execute(&mut *tx)
        .await
        .expect("dropping a leftover orphan index should succeed");
    sqlx::query(
        "CREATE UNIQUE INDEX historical_prices_epic_resolution_snapshot_time_key \
         ON historical_prices (epic, resolution, snapshot_time)",
    )
    .execute(&mut *tx)
    .await
    .expect("creating the orphan index should succeed");
    tx.commit().await.expect("transaction should commit");

    // The migration must tolerate the orphan backing index instead of
    // failing on every startup. Capture the result instead of asserting here
    // so the restore below always runs — a panic at this point would leave
    // the shared schema without its constraint and cascade into the other
    // ignored tests.
    let tolerate_result = initialize_historical_prices_table(&pool).await;

    // Restore the canonical constraint-backed state for the other tests.
    // Dropping the constraint (if any) before the index keeps the cleanup
    // robust even if a future `initialize_historical_prices_table()` were to
    // attach a constraint to the orphan index — a bare `DROP INDEX` would
    // then fail on the dependency.
    let mut tx = pool.begin().await.expect("transaction should start");
    sqlx::query(
        "ALTER TABLE historical_prices \
         DROP CONSTRAINT IF EXISTS historical_prices_epic_resolution_snapshot_time_key",
    )
    .execute(&mut *tx)
    .await
    .expect("dropping a constraint attached to the index should succeed");
    sqlx::query("DROP INDEX IF EXISTS historical_prices_epic_resolution_snapshot_time_key")
        .execute(&mut *tx)
        .await
        .expect("dropping the orphan index should succeed");
    sqlx::query(
        "ALTER TABLE historical_prices \
         ADD CONSTRAINT historical_prices_epic_resolution_snapshot_time_key \
         UNIQUE (epic, resolution, snapshot_time)",
    )
    .execute(&mut *tx)
    .await
    .expect("re-adding the constraint should succeed");
    tx.commit().await.expect("transaction should commit");

    let row = sqlx::query(
        "SELECT COUNT(*) AS n FROM pg_constraint \
         WHERE conname = 'historical_prices_epic_resolution_snapshot_time_key'",
    )
    .fetch_one(&pool)
    .await
    .expect("constraint lookup should succeed");
    let count: i64 = row.get("n");
    assert_eq!(count, 1, "the canonical unique constraint must be restored");

    assert!(
        tolerate_result.is_ok(),
        "initialization must tolerate an orphan backing index (42P07): {:?}",
        tolerate_result.err()
    );
}

#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_store_historical_prices_upsert_is_idempotent() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let epic = "TEST.ISSUE41.UPSERT";
    let resolution = "MINUTE";

    initialize_historical_prices_table(&pool)
        .await
        .expect("table initialization should succeed");
    delete_epic(&pool, epic).await;

    let prices = vec![sample_price("2024/01/15 14:30:00")];

    // First write: exactly one insert.
    let first = store_historical_prices(&pool, epic, resolution, &prices)
        .await
        .expect("first store should succeed");
    assert_eq!(first.inserted, 1, "first write must insert");
    assert_eq!(first.updated, 0);
    assert_eq!(first.skipped, 0);

    // Second write with the same conflict key: exactly one update, no insert.
    let second = store_historical_prices(&pool, epic, resolution, &prices)
        .await
        .expect("second store should succeed");
    assert_eq!(second.inserted, 0, "second write must not re-insert");
    assert_eq!(second.updated, 1, "second write must update");
    assert_eq!(second.skipped, 0);

    // Exactly one physical row survives (no duplicate, no delete).
    let row = sqlx::query("SELECT COUNT(*) AS n FROM historical_prices WHERE epic = $1")
        .bind(epic)
        .fetch_one(&pool)
        .await
        .expect("count should succeed");
    let count: i64 = row.get("n");
    assert_eq!(count, 1, "upsert must not create duplicate rows");

    delete_epic(&pool, epic).await;
}

#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_get_table_statistics_empty_epic_returns_zeroed_stats() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let epic = "TEST.ISSUE41.EMPTY";

    initialize_historical_prices_table(&pool)
        .await
        .expect("table initialization should succeed");
    delete_epic(&pool, epic).await;

    // Must not panic on NULL MIN/MAX/AVG aggregates for a zero-row epic.
    let stats = get_table_statistics(&pool, epic, None)
        .await
        .expect("statistics for an empty epic should succeed");

    assert_eq!(stats.total_records, 0);
    assert!(stats.earliest_date.is_empty());
    assert!(stats.latest_date.is_empty());
    assert!((stats.avg_close_price - 0.0).abs() < f64::EPSILON);
    assert!((stats.min_price - 0.0).abs() < f64::EPSILON);
    assert!((stats.max_price - 0.0).abs() < f64::EPSILON);
}

fn market(epic: &str, name: &str) -> MarketData {
    MarketData {
        epic: epic.to_string(),
        instrument_name: name.to_string(),
        instrument_type: InstrumentType::Shares,
        expiry: "DFB".to_string(),
        high_limit_price: Some(100.0),
        low_limit_price: Some(50.0),
        market_status: "TRADEABLE".to_string(),
        net_change: Some(1.0),
        percentage_change: Some(0.5),
        update_time: Some("2024-01-01T00:00:00Z".to_string()),
        update_time_utc: Some("2024-01-01T00:00:00Z".to_string()),
        bid: Some(75.0),
        offer: Some(76.0),
        ..Default::default()
    }
}

/// Verifies the batched (`UNNEST`) `store_market_hierarchy` stores the right
/// rows: it flattens a nested hierarchy, dedupes a duplicate epic to a single
/// instrument, and a re-run (full refresh) is idempotent (no duplicates).
#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_store_market_hierarchy_batched_dedupe_and_refresh() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let exchange = "TEST_ISSUE46";
    let service = MarketDatabaseService::new(pool.clone(), exchange.to_string());

    service
        .initialize_database()
        .await
        .expect("schema initialization should succeed");

    // n1 (E1) -> n1c (E2); n2 (E1 duplicate epic, node_id last-wins = n2).
    let child = MarketNode {
        id: "TEST_ISSUE46_n1c".to_string(),
        name: "Child".to_string(),
        children: vec![],
        markets: vec![market("TEST.ISSUE46.E2", "E2")],
    };
    let n1 = MarketNode {
        id: "TEST_ISSUE46_n1".to_string(),
        name: "Node 1".to_string(),
        children: vec![child],
        markets: vec![market("TEST.ISSUE46.E1", "E1")],
    };
    let n2 = MarketNode {
        id: "TEST_ISSUE46_n2".to_string(),
        name: "Node 2".to_string(),
        children: vec![],
        markets: vec![market("TEST.ISSUE46.E1", "E1 updated")],
    };
    let hierarchy = vec![n1, n2];

    service
        .store_market_hierarchy(&hierarchy)
        .await
        .expect("first store should succeed");

    let stats = service
        .get_statistics()
        .await
        .expect("statistics should succeed");
    assert_eq!(stats.node_count, 3, "n1 + n1c + n2");
    assert_eq!(stats.instrument_count, 2, "E1 deduped + E2");

    // Duplicate epic collapsed to one row, last occurrence's data wins.
    let row = sqlx::query(
        "SELECT node_id, instrument_name FROM market_instruments \
         WHERE epic = $1 AND exchange = $2",
    )
    .bind("TEST.ISSUE46.E1")
    .bind(exchange)
    .fetch_one(&pool)
    .await
    .expect("the deduped instrument row should exist exactly once");
    assert_eq!(row.get::<String, _>("node_id"), "TEST_ISSUE46_n2");
    assert_eq!(row.get::<String, _>("instrument_name"), "E1 updated");

    // Re-run: full refresh must not accumulate duplicates.
    service
        .store_market_hierarchy(&hierarchy)
        .await
        .expect("second store (refresh) should succeed");
    let stats2 = service
        .get_statistics()
        .await
        .expect("statistics should succeed");
    assert_eq!(stats2.node_count, 3, "refresh must not duplicate nodes");
    assert_eq!(
        stats2.instrument_count, 2,
        "refresh must not duplicate instruments"
    );

    // Clean up (instruments first for the node_id FK).
    let _ = sqlx::query("DELETE FROM market_instruments WHERE exchange = $1")
        .bind(exchange)
        .execute(&pool)
        .await;
    let _ = sqlx::query("DELETE FROM market_hierarchy_nodes WHERE exchange = $1")
        .bind(exchange)
        .execute(&pool)
        .await;
}

#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_store_transactions_dedupes_on_raw_hash() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let reference = "TEST-ISSUE41-DEDUP";

    initialize_ig_options_table(&pool)
        .await
        .expect("ig_options initialization should succeed");
    let _ = sqlx::query("DELETE FROM ig_options WHERE reference = $1")
        .bind(reference)
        .execute(&pool)
        .await;

    let tx = StoreTransaction {
        transaction_type: "DEAL".to_string(),
        amount: 12.5,
        currency: "EUR".to_string(),
        pnl_eur: Some(12.5),
        reference: reference.to_string(),
        raw_json: r#"{"reference":"TEST-ISSUE41-DEDUP","amount":12.5}"#.to_string(),
        ..Default::default()
    };
    let batch = vec![tx];

    // First ingest inserts the row.
    let first = store_transactions(&pool, &batch)
        .await
        .expect("first ingest should succeed");
    assert_eq!(first, 1, "first ingest must insert one row");

    // Re-ingesting the identical raw payload is a no-op (deduped on raw_hash).
    let second = store_transactions(&pool, &batch)
        .await
        .expect("second ingest should succeed");
    assert_eq!(second, 0, "identical payload must be deduplicated");

    let _ = sqlx::query("DELETE FROM ig_options WHERE reference = $1")
        .bind(reference)
        .execute(&pool)
        .await;
}

/// Regression for #132: storing a mixed EUR + GBP batch must succeed with
/// `pnl_eur IS NULL` for GBP rows and persist native `amount` and `currency`.
#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_store_transactions_mixed_eur_and_gbp_batch() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let ref_eur = "TEST-PR153-EUR";
    let ref_gbp = "TEST-PR153-GBP";

    initialize_ig_options_table(&pool)
        .await
        .expect("ig_options initialization should succeed");
    let _ = sqlx::query("DELETE FROM ig_options WHERE reference IN ($1, $2)")
        .bind(ref_eur)
        .bind(ref_gbp)
        .execute(&pool)
        .await;

    let eur_tx = StoreTransaction {
        transaction_type: "DEAL".to_string(),
        amount: 25.5,
        currency: "EUR".to_string(),
        pnl_eur: Some(25.5),
        reference: ref_eur.to_string(),
        raw_json: r#"{"reference":"TEST-PR153-EUR","currency":"EUR","amount":25.5}"#.to_string(),
        ..Default::default()
    };
    let gbp_tx = StoreTransaction {
        transaction_type: "DEAL".to_string(),
        amount: -14.25,
        currency: "GBP".to_string(),
        pnl_eur: None,
        reference: ref_gbp.to_string(),
        raw_json: r#"{"reference":"TEST-PR153-GBP","currency":"GBP","amount":-14.25}"#.to_string(),
        ..Default::default()
    };

    let inserted = store_transactions(&pool, &[eur_tx, gbp_tx])
        .await
        .expect("mixed EUR + GBP batch must succeed");
    assert_eq!(inserted, 2);

    let gbp_row =
        sqlx::query("SELECT amount, currency, pnl_eur FROM ig_options WHERE reference = $1")
            .bind(ref_gbp)
            .fetch_one(&pool)
            .await
            .expect("GBP row stored");
    let amount: Option<f64> = gbp_row.get("amount");
    let currency: Option<String> = gbp_row.get("currency");
    let pnl_eur: Option<f64> = gbp_row.get("pnl_eur");
    assert_eq!(amount, Some(-14.25));
    assert_eq!(currency.as_deref(), Some("GBP"));
    assert_eq!(pnl_eur, None);

    let _ = sqlx::query("DELETE FROM ig_options WHERE reference IN ($1, $2)")
        .bind(ref_eur)
        .bind(ref_gbp)
        .execute(&pool)
        .await;
}

/// Regression for #132: a legacy `ig_options` row where a `£-500.00` GBP
/// withdrawal was stored as `pnl_eur = 0.0`, `is_fee = true`, `amount = NULL`,
/// `currency = NULL` must be repaired from `raw` by `initialize_ig_options_table`.
#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_legacy_ig_options_backfill_repairs_zeroed_gbp_row() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let reference = "TEST-PR153-LEGACY-GBP";

    initialize_ig_options_table(&pool)
        .await
        .expect("ig_options initialization should succeed");
    let _ = sqlx::query("DELETE FROM ig_options WHERE reference = $1")
        .bind(reference)
        .execute(&pool)
        .await;

    let raw_gbp = serde_json::json!({
        "date": "2024-01-15",
        "dateUtc": "2024-01-15T10:30:00",
        "openDateUtc": "2024-01-15T10:30:00",
        "instrumentName": "Withdrawal",
        "period": "-",
        "profitAndLoss": "£-500.00",
        "transactionType": "WITH",
        "reference": reference,
        "openLevel": "0",
        "closeLevel": "0",
        "size": "0",
        "currency": "GBP",
        "cashTransaction": true
    })
    .to_string();

    // Seed a legacy-shaped row with zeroed pnl_eur, wrong is_fee = true, and
    // NULL amount/currency.
    sqlx::query(
        r#"
        INSERT INTO ig_options (
            reference, deal_date, transaction_type, amount, currency,
            pnl_eur, is_fee, raw, raw_hash
        )
        VALUES ($1, NOW(), 'WITH', NULL, NULL, 0.0, TRUE, $2, md5($2))
        "#,
    )
    .bind(reference)
    .bind(&raw_gbp)
    .execute(&pool)
    .await
    .expect("seed legacy row");

    // Re-running initialization must backfill from `raw` via StoreTransaction::try_from.
    initialize_ig_options_table(&pool)
        .await
        .expect("backfill migration should succeed");

    let row = sqlx::query(
        "SELECT amount, currency, pnl_eur, is_fee FROM ig_options WHERE reference = $1",
    )
    .bind(reference)
    .fetch_one(&pool)
    .await
    .expect("repaired row exists");
    let amount: Option<f64> = row.get("amount");
    let currency: Option<String> = row.get("currency");
    let pnl_eur: Option<f64> = row.get("pnl_eur");
    let is_fee: bool = row.get("is_fee");
    assert_eq!(amount, Some(-500.0));
    assert_eq!(currency.as_deref(), Some("GBP"));
    assert_eq!(pnl_eur, None);
    assert!(!is_fee);

    let _ = sqlx::query("DELETE FROM ig_options WHERE reference = $1")
        .bind(reference)
        .execute(&pool)
        .await;
}

/// Regression for #160:
/// 1) A malformed legacy row with duplicate signs (`E--0.50`) is rejected by
///    `StoreTransaction::try_from` and left unchanged by
///    `initialize_ig_options_table` instead of flipping to `+0.50`.
/// 2) A valid `WITH` row previously stored with raw symbol `currency = 'E'`,
///    `amount = -0.50`, `pnl_eur = NULL`, `is_fee = false` is repaired to
///    `(-0.50, 'EUR', Some(-0.50), true)`, and a second initialization makes no
///    further changes.
#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_ig_options_backfill_repairs_currency_symbols_and_preserves_duplicate_sign_rows() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let ref_dup = "TEST-DUP-SIGN-160";
    let ref_sym = "TEST-EUR-SYM-160";
    initialize_ig_options_table(&pool)
        .await
        .expect("ig_options initialization should succeed");
    let _ = sqlx::query("DELETE FROM ig_options WHERE reference IN ($1, $2)")
        .bind(ref_dup)
        .bind(ref_sym)
        .execute(&pool)
        .await;

    let raw_dup = serde_json::json!({
        "date": "2024-01-15",
        "dateUtc": "2024-01-15T10:30:00",
        "openDateUtc": "2024-01-15T10:30:00",
        "instrumentName": "Withdrawal",
        "period": "-",
        "profitAndLoss": "E--0.50",
        "transactionType": "WITH",
        "reference": ref_dup,
        "openLevel": "0",
        "closeLevel": "0",
        "size": "0",
        "currency": "E",
        "cashTransaction": true
    })
    .to_string();

    let raw_sym = serde_json::json!({
        "date": "2024-01-15",
        "dateUtc": "2024-01-15T10:30:00",
        "openDateUtc": "2024-01-15T10:30:00",
        "instrumentName": "Withdrawal",
        "period": "-",
        "profitAndLoss": "E-0.50",
        "transactionType": "WITH",
        "reference": ref_sym,
        "openLevel": "0",
        "closeLevel": "0",
        "size": "0",
        "currency": "E",
        "cashTransaction": true
    })
    .to_string();

    // Case 1: duplicate sign row with NULL amount/currency and pnl_eur = -0.50.
    sqlx::query(
        r#"
        INSERT INTO ig_options (
            reference, deal_date, transaction_type, amount, currency,
            pnl_eur, is_fee, raw, raw_hash
        )
        VALUES ($1, NOW(), 'WITH', NULL, NULL, -0.50, TRUE, $2, md5($2))
        "#,
    )
    .bind(ref_dup)
    .bind(&raw_dup)
    .execute(&pool)
    .await
    .expect("seed duplicate-sign row");

    // Case 2: valid row previously stored with unnormalized currency 'E',
    // NULL pnl_eur, and is_fee = false.
    sqlx::query(
        r#"
        INSERT INTO ig_options (
            reference, deal_date, transaction_type, amount, currency,
            pnl_eur, is_fee, raw, raw_hash
        )
        VALUES ($1, NOW(), 'WITH', -0.50, 'E', NULL, FALSE, $2, md5($2))
        "#,
    )
    .bind(ref_sym)
    .bind(&raw_sym)
    .execute(&pool)
    .await
    .expect("seed raw-symbol row");

    initialize_ig_options_table(&pool)
        .await
        .expect("first backfill should succeed");

    let dup_row = sqlx::query(
        "SELECT amount, currency, pnl_eur, is_fee FROM ig_options WHERE reference = $1",
    )
    .bind(ref_dup)
    .fetch_one(&pool)
    .await
    .expect("malformed row preserved");
    assert_eq!(dup_row.get::<Option<f64>, _>("amount"), None);
    assert_eq!(dup_row.get::<Option<String>, _>("currency"), None);
    assert_eq!(dup_row.get::<Option<f64>, _>("pnl_eur"), Some(-0.50));
    assert!(dup_row.get::<bool, _>("is_fee"));

    let sym_row = sqlx::query(
        "SELECT amount, currency, pnl_eur, is_fee, raw, raw_hash FROM ig_options WHERE reference = $1",
    )
    .bind(ref_sym)
    .fetch_one(&pool)
    .await
    .expect("symbol row repaired");
    assert_eq!(sym_row.get::<Option<f64>, _>("amount"), Some(-0.50));
    assert_eq!(
        sym_row.get::<Option<String>, _>("currency").as_deref(),
        Some("EUR")
    );
    assert_eq!(sym_row.get::<Option<f64>, _>("pnl_eur"), Some(-0.50));
    assert!(sym_row.get::<bool, _>("is_fee"));
    let orig_raw: String = sym_row.get("raw");
    let orig_hash: String = sym_row.get("raw_hash");

    // Second initialization must be a no-op on the repaired row.
    initialize_ig_options_table(&pool)
        .await
        .expect("second backfill should be idempotent");
    let sym_row_after = sqlx::query(
        "SELECT amount, currency, pnl_eur, is_fee, raw, raw_hash FROM ig_options WHERE reference = $1",
    )
    .bind(ref_sym)
    .fetch_one(&pool)
    .await
    .expect("repaired row still present");
    assert_eq!(sym_row_after.get::<Option<f64>, _>("amount"), Some(-0.50));
    assert_eq!(
        sym_row_after
            .get::<Option<String>, _>("currency")
            .as_deref(),
        Some("EUR")
    );
    assert_eq!(sym_row_after.get::<Option<f64>, _>("pnl_eur"), Some(-0.50));
    assert!(sym_row_after.get::<bool, _>("is_fee"));
    assert_eq!(sym_row_after.get::<String, _>("raw"), orig_raw);
    assert_eq!(sym_row_after.get::<String, _>("raw_hash"), orig_hash);

    let _ = sqlx::query("DELETE FROM ig_options WHERE reference IN ($1, $2)")
        .bind(ref_dup)
        .bind(ref_sym)
        .execute(&pool)
        .await;
}

/// Regression for #129: storing the same node ID and EPIC under two exchanges
/// (`IG_EU` and `IG_UK`) and refreshing each independently must keep both
/// exchanges isolated without overwriting or duplicating rows.
#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_market_hierarchy_multi_exchange_isolation_and_refresh() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let ex_eu = "TEST_EXCHANGE_EU_129";
    let ex_uk = "TEST_EXCHANGE_UK_129";

    let svc_eu = MarketDatabaseService::new(pool.clone(), ex_eu.to_string());
    let svc_uk = MarketDatabaseService::new(pool.clone(), ex_uk.to_string());
    svc_eu.initialize_database().await.expect("init EU");
    svc_uk.initialize_database().await.expect("init UK");

    let make_hierarchy = |name_suffix: &str| {
        vec![MarketNode {
            id: "SHARED-NODE-129".to_string(),
            name: format!("Indices {name_suffix}"),
            children: vec![],
            markets: vec![MarketData {
                epic: "IX.D.SHARED.129.IP".to_string(),
                instrument_name: format!("FTSE 100 {name_suffix}"),
                instrument_type: InstrumentType::Indices,
                expiry: "DFB".to_string(),
                ..Default::default()
            }],
        }]
    };

    svc_eu
        .store_market_hierarchy(&make_hierarchy("EU"))
        .await
        .expect("store EU");
    svc_uk
        .store_market_hierarchy(&make_hierarchy("UK"))
        .await
        .expect("store UK");

    // Refresh both independently.
    svc_eu
        .store_market_hierarchy(&make_hierarchy("EU-v2"))
        .await
        .expect("refresh EU");
    svc_uk
        .store_market_hierarchy(&make_hierarchy("UK-v2"))
        .await
        .expect("refresh UK");

    let stats_eu = svc_eu.get_statistics().await.expect("stats EU");
    let stats_uk = svc_uk.get_statistics().await.expect("stats UK");
    assert_eq!(stats_eu.node_count, 1);
    assert_eq!(stats_eu.instrument_count, 1);
    assert_eq!(stats_uk.node_count, 1);
    assert_eq!(stats_uk.instrument_count, 1);

    for ex in [ex_eu, ex_uk] {
        let _ = sqlx::query("DELETE FROM market_instruments WHERE exchange = $1")
            .bind(ex)
            .execute(&pool)
            .await;
        let _ = sqlx::query("DELETE FROM market_hierarchy_nodes WHERE exchange = $1")
            .bind(ex)
            .execute(&pool)
            .await;
    }
}

/// Regression for #129: migrating a legacy single-column PK database where a
/// shared node was moved to UK while a distinct EU instrument still references
/// that node ID must repair the missing `(EU, node_id)` row instead of aborting.
#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_legacy_single_pk_migration_repairs_cross_exchange_orphan() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let schema = "test_legacy_migration_129";
    sqlx::query("DROP SCHEMA IF EXISTS test_legacy_migration_129 CASCADE")
        .execute(&pool)
        .await
        .expect("drop scratch schema");
    sqlx::query("CREATE SCHEMA test_legacy_migration_129")
        .execute(&pool)
        .await
        .expect("create scratch schema");

    // Create a dedicated connection pinned to the scratch schema so we can
    // construct the legacy 1-column PK schema safely without touching `public`.
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL set");
    let sep = if url.contains('?') { '&' } else { '?' };
    let scoped_url = format!("{url}{sep}options=-csearch_path%3D{schema}");
    let scoped_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&scoped_url)
        .await
        .expect("connect scoped pool");

    sqlx::query(
        r#"
        CREATE TABLE market_hierarchy_nodes (
            id VARCHAR(255) PRIMARY KEY,
            name VARCHAR(500) NOT NULL,
            parent_id VARCHAR(255) REFERENCES market_hierarchy_nodes(id),
            level INTEGER NOT NULL DEFAULT 0,
            path TEXT NOT NULL,
            exchange VARCHAR(100) NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(&scoped_pool)
    .await
    .expect("create legacy nodes table");
    sqlx::query(
        r#"
        CREATE TABLE market_instruments (
            epic VARCHAR(255) PRIMARY KEY,
            instrument_name VARCHAR(500) NOT NULL,
            instrument_type VARCHAR(100) NOT NULL,
            expiry VARCHAR(100) NOT NULL,
            high_limit_price DOUBLE PRECISION,
            low_limit_price DOUBLE PRECISION,
            market_status VARCHAR(50) NOT NULL,
            net_change DOUBLE PRECISION,
            percentage_change DOUBLE PRECISION,
            update_time VARCHAR(50),
            update_time_utc VARCHAR(50),
            bid DOUBLE PRECISION,
            offer DOUBLE PRECISION,
            delay_time INTEGER DEFAULT 0,
            streaming_prices_available BOOLEAN DEFAULT FALSE,
            market_modes TEXT[],
            scaling_factor INTEGER DEFAULT 1,
            market_id VARCHAR(255),
            node_id VARCHAR(255) REFERENCES market_hierarchy_nodes(id),
            exchange VARCHAR(100) NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(&scoped_pool)
    .await
    .expect("create legacy instruments table");

    // Shared node overwritten to UK while EU instrument still points to it.
    sqlx::query(
        "INSERT INTO market_hierarchy_nodes (id, name, parent_id, level, path, exchange) \
         VALUES ('NODE-1', 'Indices', NULL, 0, 'Indices', 'UK')",
    )
    .execute(&scoped_pool)
    .await
    .expect("seed shared node");
    sqlx::query(
        "INSERT INTO market_instruments (epic, instrument_name, instrument_type, expiry, market_status, node_id, exchange) \
         VALUES ('EU.EPIC.1', 'EU Index', 'INDICES', 'DFB', 'TRADEABLE', 'NODE-1', 'EU'), \
                ('UK.EPIC.1', 'UK Index', 'INDICES', 'DFB', 'TRADEABLE', 'NODE-1', 'UK')",
    )
    .execute(&scoped_pool)
    .await
    .expect("seed EU and UK instruments");

    let svc = MarketDatabaseService::new(scoped_pool.clone(), "UK".to_string());
    svc.initialize_database()
        .await
        .expect("legacy migration must repair cross-exchange reference and succeed");

    let node_count: i64 = sqlx::query("SELECT COUNT(*) AS n FROM market_hierarchy_nodes")
        .fetch_one(&scoped_pool)
        .await
        .expect("count nodes")
        .get("n");
    assert_eq!(
        node_count, 2,
        "migration must clone the missing (EU, NODE-1) node row"
    );

    drop(scoped_pool);
    let _ = sqlx::query("DROP SCHEMA IF EXISTS test_legacy_migration_129 CASCADE")
        .execute(&pool)
        .await;
}

/// Regression for #141: batched `store_historical_prices` (>500 rows) with
/// duplicates inside a batch and across batch boundaries must persist exact
/// deduplicated rows and report accurate `StorageStats`.
#[tokio::test]
#[ignore = "requires a live PostgreSQL via DATABASE_URL"]
async fn test_store_historical_prices_large_batch_with_intra_and_cross_batch_duplicates() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let epic = "TEST.PR153.BATCH.IP";
    let resolution = "MINUTE";

    initialize_historical_prices_table(&pool)
        .await
        .expect("init historical_prices");
    delete_epic(&pool, epic).await;

    // Build 1,100 unique timestamps (crossing the 500-row chunk boundary twice)
    // plus 10 intra-batch duplicates and 10 cross-batch duplicates.
    let base = chrono::NaiveDate::from_ymd_opt(2025, 1, 1)
        .expect("valid date")
        .and_hms_opt(0, 0, 0)
        .expect("valid time");
    let mut prices: Vec<HistoricalPrice> = (0..1_100i64)
        .map(|i| {
            let ts = (base + chrono::Duration::minutes(i))
                .format("%Y/%m/%d %H:%M:%S")
                .to_string();
            sample_price(&ts)
        })
        .collect();
    // Intra-batch duplicates (indices 0..10 duplicated into chunk 0)
    for i in 0..10 {
        prices.insert(50 + i, prices[i].clone());
    }
    // Cross-batch duplicates (indices 0..10 duplicated into chunk 2)
    for i in 0..10 {
        prices.push(prices[i].clone());
    }

    let stats = store_historical_prices(&pool, epic, resolution, &prices)
        .await
        .expect("batched store must succeed");
    assert_eq!(
        stats.inserted, 1_100,
        "must insert exactly 1,100 unique rows"
    );
    assert_eq!(
        stats.updated, 20,
        "must count all 20 intra- and cross-batch duplicates as updated"
    );
    assert_eq!(stats.skipped, 0, "must not skip valid timestamps");

    let count: i64 = sqlx::query("SELECT COUNT(*) AS n FROM historical_prices WHERE epic = $1")
        .bind(epic)
        .fetch_one(&pool)
        .await
        .expect("count rows")
        .get("n");
    assert_eq!(count, 1_100);

    delete_epic(&pool, epic).await;
}
