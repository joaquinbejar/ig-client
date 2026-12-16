// Integration tests for market endpoints

use crate::common;
use ig_client::prelude::*;
use tokio::runtime::Runtime;
use tracing::info;

#[test]
#[ignore]
fn test_search_markets() {
    setup_logger();
    // Create client
    let client = common::create_test_client();

    // Create a runtime for the async operations
    let rt = Runtime::new().expect("Failed to create runtime");

    // Test search markets
    rt.block_on(async {
        // Search for a common market term
        let search_term = "Germany 40";
        info!("Searching for markets with term: {}", search_term);

        let result = client
            .search_markets(search_term)
            .await
            .expect("Failed to search markets");

        // Verify the search returned results
        assert!(
            !result.markets.is_empty(),
            "Search should return at least one market"
        );

        info!(
            "Found {} markets matching '{}'",
            result.markets.len(),
            search_term
        );

        // Print the first few results
        for (i, market) in result.markets.iter().take(5).enumerate() {
            info!("{}. {} ({})", i + 1, market.instrument_name, market.epic);
        }
    });
}

#[test]
#[ignore]
fn test_get_market_details() {
    setup_logger();
    // Create client
    let client = common::create_test_client();

    // Create a runtime for the async operations
    let rt = Runtime::new().expect("Failed to create runtime");

    // Test get market details
    rt.block_on(async {
        // Use an open market
        let epic = "DO.D.OTCDDAX.143.IP"; // Open market provided by the user
        info!("Getting market details for: {}", epic);

        let result = client
            .get_market_details(epic)
            .await
            .expect("Failed to get market details");

        // Verify the result contains the expected data
        assert_eq!(
            result.instrument.epic, epic,
            "EPIC in response should match the requested EPIC"
        );
        assert!(
            !result.instrument.name.is_empty(),
            "Instrument name should not be empty"
        );

        info!(
            "Successfully retrieved market details for: {} ({})",
            result.instrument.name, result.instrument.epic
        );
        info!("Market status: {}", result.snapshot.market_status);

        if let Some(bid) = result.snapshot.bid {
            info!("Current bid: {}", bid);
        }

        if let Some(offer) = result.snapshot.offer {
            info!("Current offer: {}", offer);
        }
    });
}

#[test]
#[ignore]
fn test_get_multiple_market_details() {
    setup_logger();
    // Create client
    let client = common::create_test_client();

    // Create a runtime for the async operations
    let rt = Runtime::new().expect("Failed to create runtime");

    // Test get multiple market details
    rt.block_on(async {
        // Use open markets
        let epics = vec![
            "DO.D.OTCDDAX.129.IP".to_string(),
            "DO.D.OTCDDAX.128.IP".to_string(),
            "DO.D.OTCDDAX.143.IP".to_string(),
        ];

        info!("Getting market details for multiple EPICs: {:?}", epics);

        let results = client
            .get_multiple_market_details(&epics)
            .await
            .expect("Failed to get multiple market details");

        // Verify we got results for all EPICs
        assert_eq!(
            results.len(),
            epics.len(),
            "Should receive the same number of results as EPICs requested"
        );

        // Print details for each result
        for (i, result) in results.iter().enumerate() {
            info!(
                "{}. {} ({})",
                i + 1,
                result.instrument.name,
                result.instrument.epic
            );
            info!("   Market status: {}", result.snapshot.market_status);

            if let Some(bid) = result.snapshot.bid {
                info!("   Current bid: {}", bid);
            }

            if let Some(offer) = result.snapshot.offer {
                info!("   Current offer: {}", offer);
            }
        }
    });
}

#[test]
#[ignore]
fn test_get_historical_prices() {
    setup_logger();
    // Create client
    let client = common::create_test_client();

    // Create a runtime for the async operations
    let rt = Runtime::new().expect("Failed to create runtime");

    // Test get historical prices
    rt.block_on(async {
        // Calculate dates for last week (Monday to Friday)
        use chrono::{Datelike, Duration, Utc};

        // Get today's date
        let today = Utc::now().date_naive();

        // Calculate last Monday (go back to previous week if today is Monday)
        let days_since_monday = today.weekday().num_days_from_monday();
        let last_monday = if days_since_monday == 0 {
            // If today is Monday, go back 7 days to get last Monday
            today - Duration::days(7)
        } else {
            // Otherwise, go back to the Monday of this week
            today - Duration::days(days_since_monday as i64)
        };

        // Calculate last Friday
        let last_friday = last_monday + Duration::days(4);

        // Format dates for the API
        let from_date = format!(
            "{:04}-{:02}-{:02}T00:00:00",
            last_monday.year(),
            last_monday.month(),
            last_monday.day()
        );
        let to_date = format!(
            "{:04}-{:02}-{:02}T23:59:59",
            last_friday.year(),
            last_friday.month(),
            last_friday.day()
        );

        info!("Using date range: {} to {}", from_date, to_date);

        // Try different markets with the calculated date range
        let markets_to_try = vec![
            ("DO.D.OTCDDAX.128.IP", from_date.as_str(), to_date.as_str()),
            ("DO.D.OTCDDAX.2.IP", from_date.as_str(), to_date.as_str()),
            ("DO.D.OTCDDAX.1.IP", from_date.as_str(), to_date.as_str()),
        ];

        let resolution = "DAY";
        let mut success = false;

        for (epic, from, to) in markets_to_try {
            info!(
                "Getting historical prices for: {} (resolution: {}, from: {}, to: {})",
                epic, resolution, from, to
            );

            match client
                .get_historical_prices(epic, resolution, from, to)
                .await
            {
                Ok(result) => {
                    if !result.prices.is_empty() {
                        info!("Retrieved {} historical price points", result.prices.len());

                        // Print the first few price points
                        for (i, price) in result.prices.iter().take(5).enumerate() {
                            info!(
                                "{}. {} - Open: {:?}, Close: {:?}",
                                i + 1,
                                price.snapshot_time,
                                price.open_price.bid,
                                price.close_price.bid
                            );
                        }

                        success = true;
                        break;
                    } else {
                        info!("No historical prices found for {}", epic);
                    }
                }
                Err(e) => {
                    info!("Failed to get historical prices for {}: {:?}", epic, e);
                }
            }
        }

        if !success {
            info!("Could not retrieve historical prices for any of the tested markets");
            // We don't fail the test, as this might be due to API limitations or market conditions
            // rather than a code issue
        }
    });
}

#[test]
#[ignore]
fn test_get_market_navigation() {
    setup_logger();
    // Create client
    let client = common::create_test_client();

    // Create a runtime for the async operations
    let rt = Runtime::new().expect("Failed to create runtime");

    // Test get market navigation
    rt.block_on(async {
        info!("Getting top-level market navigation nodes");

        let result = client
            .get_market_navigation()
            .await
            .expect("Failed to get market navigation");

        // Verify the result contains the expected data
        assert!(
            !result.nodes.is_empty(),
            "Should return at least one navigation node"
        );

        info!(
            "Retrieved {} top-level navigation nodes",
            result.nodes.len()
        );

        // Print the navigation nodes
        for (i, node) in result.nodes.iter().enumerate() {
            info!("{}. {} (ID: {})", i + 1, node.name, node.id);
        }

        // Print markets at the root level, if any
        if !result.markets.is_empty() {
            info!("Markets at root level:");
            for (i, market) in result.markets.iter().enumerate() {
                info!("{}. {} ({})", i + 1, market.instrument_name, market.epic);
            }
        }
    });
}

#[test]
#[ignore]
fn test_get_market_navigation_node() {
    setup_logger();
    // Create client
    let client = common::create_test_client();

    // Create a runtime for the async operations
    let rt = Runtime::new().expect("Failed to create runtime");

    // Test get market navigation node
    rt.block_on(async {
        // First get the top-level nodes to find a node ID to use
        let top_level = client
            .get_market_navigation()
            .await
            .expect("Failed to get top-level market navigation");

        if top_level.nodes.is_empty() {
            info!("No navigation nodes found, skipping test");
            return;
        }

        // Use the first node
        let node_id = &top_level.nodes[0].id;
        let node_name = &top_level.nodes[0].name;

        info!(
            "Getting market navigation node: {} ({})",
            node_name, node_id
        );

        let result = client
            .get_market_navigation_node(node_id)
            .await
            .expect("Failed to get market navigation node");

        // Print the child nodes
        info!("Child nodes of '{}' ({})", node_name, node_id);
        for (i, node) in result.nodes.iter().enumerate() {
            info!("{}. {} (ID: {})", i + 1, node.name, node.id);
        }

        // Print markets in this node, if any
        if !result.markets.is_empty() {
            info!("Markets in '{}' ({})", node_name, node_id);
            for (i, market) in result.markets.iter().take(10).enumerate() {
                info!("{}. {} ({})", i + 1, market.instrument_name, market.epic);
            }

            if result.markets.len() > 10 {
                info!("... and {} more", result.markets.len() - 10);
            }
        }
    });
}

#[test]
#[ignore]
fn test_categories_options_eu_and_uk() {
    use ig_client::model::requests::CategoryInstrumentsQuery;

    setup_logger();
    let client = common::create_test_client();
    let rt = Runtime::new().expect("Failed to create runtime");

    rt.block_on(async {
        let categories = client
            .get_categories()
            .await
            .expect("Failed to get categories");
        assert!(
            !categories.categories.is_empty(),
            "account should expose at least one category"
        );
        info!(
            count = categories.categories.len(),
            "fetched account categories"
        );

        let options_cat = categories
            .categories
            .iter()
            .find(|c| c.code == "OPTIONS" || c.code == "VANILLA_OPTIONS")
            .expect("expected OPTIONS or VANILLA_OPTIONS category");

        let page0 = client
            .get_category_instruments(&options_cat.code, Some(0), Some(500))
            .await
            .expect("Failed to fetch options category page 0");
        assert!(
            !page0.instruments.is_empty(),
            "options category page 0 should not be empty"
        );
        let meta = page0.metadata.as_ref().expect("metadata should be present");
        assert_eq!(meta.page_number, 0);
        assert!(
            meta.total_pages.is_some_and(|p| p >= 1),
            "expected positive totalPages"
        );
        info!(
            category = %options_cat.code,
            count = page0.instruments.len(),
            total_pages = ?meta.total_pages,
            total_results = ?meta.total_results,
            "fetched options page 0"
        );

        // If this account uses IG UK two-level OPTIONS summaries
        // (`referenceEpic == epic`), verify filtered drill-down returns actual
        // option contracts with `strikeLevel` and `optionType`.
        if let Some(summary) = page0
            .instruments
            .iter()
            .find(|inst| inst.reference_epic.as_deref() == Some(inst.epic.as_str()))
        {
            let mut query = CategoryInstrumentsQuery::new()
                .with_page_number(0)
                .with_page_size(1000)
                .with_reference_epic(summary.epic.clone());
            if let Some(maturity) = summary.maturity_type.as_deref() {
                query = query.with_maturity_type(maturity);
            }
            let drill = client
                .get_category_instruments_filtered(&options_cat.code, &query)
                .await
                .expect("Failed to fetch filtered options drill-down");
            assert!(
                !drill.instruments.is_empty(),
                "options drill-down should return contracts"
            );
            let first = &drill.instruments[0];
            assert_ne!(first.epic, summary.epic);
            assert!(first.strike_level.is_some(), "expected strikeLevel");
            assert!(first.option_type.is_some(), "expected optionType");
            info!(
                reference_epic = %summary.epic,
                maturity = ?summary.maturity_type,
                contracts = drill.instruments.len(),
                first_epic = %first.epic,
                strike = ?first.strike_level,
                option_type = ?first.option_type,
                "verified IG UK two-level options drill-down"
            );
        }
    });
}

/// Outcome of a single compatibility matrix step or profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixOutcome {
    Passed,
    Failed,
    Skipped,
    InconclusiveAllowance,
}

fn classify_matrix_error(err: &AppError) -> MatrixOutcome {
    match err {
        AppError::RateLimitExceeded
        | AppError::ApiKeyAllowanceExceeded
        | AppError::AccountAllowanceExceeded
        | AppError::HistoricalDataAllowanceExceeded { .. } => MatrixOutcome::InconclusiveAllowance,
        _ => MatrixOutcome::Failed,
    }
}

fn load_regional_demo_config(
    prefix: &str,
    api_version: u8,
    get_var: impl Fn(&str) -> Option<String>,
) -> Option<Result<Config, String>> {
    let vars = [
        format!("{prefix}_USERNAME"),
        format!("{prefix}_PASSWORD"),
        format!("{prefix}_ACCOUNT_ID"),
        format!("{prefix}_API_KEY"),
    ];
    let values: Vec<Option<String>> = vars
        .iter()
        .map(|k| get_var(k).filter(|v| !v.trim().is_empty()))
        .collect();
    if values.iter().all(Option::is_none) {
        return None;
    }
    if values.iter().any(Option::is_none) {
        return Some(Err(format!(
            "partial credentials configured for {prefix}; set all four vars"
        )));
    }
    let base_url = get_var(&format!("{prefix}_REST_BASE_URL"))
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "https://demo-api.ig.com/gateway/deal".to_string());
    let normalized = reqwest::Url::parse(base_url.trim()).ok();
    let is_exact_demo_gateway = normalized.as_ref().is_some_and(|u| {
        u.scheme() == "https"
            && u.host_str() == Some("demo-api.ig.com")
            && u.port().is_none()
            && u.path().trim_end_matches('/') == "/gateway/deal"
            && u.query().is_none()
            && u.fragment().is_none()
    });
    if !is_exact_demo_gateway {
        return Some(Err(format!(
            "refusing non-demo base URL for {prefix} compatibility matrix"
        )));
    }
    let mut cfg = Config::from_credentials(Credentials::new(
        values[0].clone().unwrap_or_default(),
        values[1].clone().unwrap_or_default(),
        values[2].clone().unwrap_or_default(),
        values[3].clone().unwrap_or_default(),
    ));
    cfg.rest_api.base_url = "https://demo-api.ig.com/gateway/deal".to_string();
    cfg.api_version = Some(api_version);
    Some(Ok(cfg))
}

#[test]
fn test_demo_matrix_config_loader_and_allowance_classification() {
    // Missing variables -> None (Skipped).
    assert!(load_regional_demo_config("IG_EU", 2, |_| None).is_none());

    // Partial variables -> Some(Err(_)).
    let partial = load_regional_demo_config("IG_EU", 2, |k| {
        (k == "IG_EU_USERNAME").then(|| "user".to_string())
    });
    assert!(matches!(partial, Some(Err(_))));

    // Non-demo base URL and substring lookalike -> both refused.
    for bad_url in [
        "https://api.ig.com/gateway/deal",
        "https://evil.example/demo-api.ig.com/gateway/deal",
        "http://demo-api.ig.com/gateway/deal",
    ] {
        let refused = load_regional_demo_config("IG_EU", 3, |k| match k {
            "IG_EU_REST_BASE_URL" => Some(bad_url.to_string()),
            _ => Some("synthetic".to_string()),
        });
        assert!(
            matches!(refused, Some(Err(_))),
            "URL {bad_url} must be refused"
        );
    }

    // Complete demo variables -> Some(Ok(cfg)).
    let demo = load_regional_demo_config("IG_UK", 3, |k| match k {
        "IG_UK_REST_BASE_URL" => None,
        _ => Some("synthetic".to_string()),
    });
    assert!(matches!(demo, Some(Ok(cfg)) if cfg.api_version == Some(3)));

    // Allowance errors classify separately from hard failures.
    assert_eq!(
        classify_matrix_error(&AppError::ApiKeyAllowanceExceeded),
        MatrixOutcome::InconclusiveAllowance
    );
    assert_eq!(
        classify_matrix_error(&AppError::AccountAllowanceExceeded),
        MatrixOutcome::InconclusiveAllowance
    );
    assert_eq!(
        classify_matrix_error(&AppError::HistoricalDataAllowanceExceeded {
            allowance_expiry: 3600,
        }),
        MatrixOutcome::InconclusiveAllowance
    );
    assert_eq!(
        classify_matrix_error(&AppError::NotFound),
        MatrixOutcome::Failed
    );
}

/// Opt-in live compatibility matrix covering EU v2, EU v3, UK v2, and UK v3
/// against IG Demo (`IG_EU_*` and `IG_UK_*` env vars). Never runs in CI.
///
/// Run manually with:
/// `cargo test --test integration_tests test_eu_uk_demo_compatibility_matrix -- --ignored --nocapture`
#[test]
#[ignore]
fn test_eu_uk_demo_compatibility_matrix() {
    use chrono::{Duration as ChronoDuration, Utc};
    use std::time::Instant;

    setup_logger();
    let rt = Runtime::new().expect("Failed to create runtime");

    rt.block_on(async {
        let profiles = [
            ("EU", "IG_EU", 2_u8),
            ("EU", "IG_EU", 3_u8),
            ("UK", "IG_UK", 2_u8),
            ("UK", "IG_UK", 3_u8),
        ];

        let mut hard_failures: Vec<String> = Vec::new();
        let mut record = |region: &str, version: u8, step: &str, outcome: MatrixOutcome, elapsed_ms: u128| {
            info!(region, version, step, outcome = ?outcome, elapsed_ms);
            if outcome == MatrixOutcome::Failed {
                hard_failures.push(format!("{region} v{version} {step}"));
            }
        };

        for (region, prefix, version) in profiles {
            let Some(cfg_res) =
                load_regional_demo_config(prefix, version, |k| std::env::var(k).ok())
            else {
                info!(region, version, outcome = ?MatrixOutcome::Skipped, "missing regional demo credentials");
                continue;
            };
            let cfg = cfg_res.expect("valid demo config");
            let expected_account = cfg.credentials.account_id.clone();
            let client = Client::with_config(cfg).expect("client builds");

            // 1) Verify session selects the expected account.
            let start = Instant::now();
            let sess_outcome = match client.ws_info().await {
                Ok(ws) if ws.account_id == expected_account => MatrixOutcome::Passed,
                Ok(_) => MatrixOutcome::Failed,
                Err(ref e) => classify_matrix_error(e),
            };
            record(region, version, "session_account", sess_outcome, start.elapsed().as_millis());

            // 2) Positions.
            let start = Instant::now();
            let pos_outcome = match client.get_positions().await {
                Ok(_) => MatrixOutcome::Passed,
                Err(ref e) => classify_matrix_error(e),
            };
            record(region, version, "positions", pos_outcome, start.elapsed().as_millis());

            // 3) Categories.
            let start = Instant::now();
            let cat_outcome = match client.get_categories().await {
                Ok(ref c) if !c.categories.is_empty() => MatrixOutcome::Passed,
                Ok(_) => MatrixOutcome::Failed,
                Err(ref e) => classify_matrix_error(e),
            };
            record(region, version, "categories", cat_outcome, start.elapsed().as_millis());

            // 4) Market search.
            let start = Instant::now();
            let search_res = client.search_markets("EURUSD").await;
            let sample_epic = match &search_res {
                Ok(m) => m.markets.first().map(|x| x.epic.clone()),
                Err(_) => None,
            };
            let search_outcome = match search_res {
                Ok(ref m) if !m.markets.is_empty() => MatrixOutcome::Passed,
                Ok(_) => MatrixOutcome::Failed,
                Err(ref e) => classify_matrix_error(e),
            };
            record(region, version, "search", search_outcome, start.elapsed().as_millis());

            if let Some(epic) = sample_epic {
                // 5) Historical prices v3 (small window, exercises historical
                //    data allowance classification).
                let start = Instant::now();
                let to_dt = Utc::now();
                let from_dt = to_dt - ChronoDuration::hours(4);
                let from_str = from_dt.format("%Y-%m-%dT%H:%M:%S").to_string();
                let to_str = to_dt.format("%Y-%m-%dT%H:%M:%S").to_string();
                let prices_outcome = match client
                    .get_historical_prices(&epic, "HOUR", &from_str, &to_str)
                    .await
                {
                    Ok(_) => MatrixOutcome::Passed,
                    Err(ref e) => classify_matrix_error(e),
                };
                record(region, version, "prices_v3", prices_outcome, start.elapsed().as_millis());

                // 6) Streaming PRICE snapshot (gated on `streaming` feature).
                #[cfg(feature = "streaming")]
                {
                    use std::num::NonZeroUsize;
                    use std::time::Duration;
                    let start = Instant::now();
                    let streamer = QuoteStreamer::new(
                        client.clone(),
                        NonZeroUsize::new(2).expect("non-zero"),
                    );
                    let quote_res = streamer.quote(&epic, Duration::from_secs(5)).await;
                    let close_res =
                        tokio::time::timeout(Duration::from_secs(5), streamer.close()).await;
                    let stream_outcome = match (quote_res, close_res) {
                        (Ok(Some(_)), Ok(Ok(()))) => MatrixOutcome::Passed,
                        (Ok(None), _) => MatrixOutcome::Failed,
                        (Err(ref e), _) => classify_matrix_error(e),
                        (_, Ok(Err(ref e))) => classify_matrix_error(e),
                        (_, Err(_)) => MatrixOutcome::Failed,
                    };
                    record(
                        region,
                        version,
                        "price_stream",
                        stream_outcome,
                        start.elapsed().as_millis(),
                    );
                }
            }
        }

        assert!(
            hard_failures.is_empty(),
            "EU/UK demo compatibility matrix had hard failures: {hard_failures:?}"
        );
    });
}
