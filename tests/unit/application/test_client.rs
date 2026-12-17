use ig_client::application::client::Client;
use ig_client::application::config::{Config, Credentials, RestApiConfig};
use ig_client::application::interfaces::market::MarketService;
use ig_client::error::AppError;

#[tokio::test]
async fn get_multiple_market_details_empty_returns_default() {
    let client = Client::try_new().expect("client construction should succeed");
    let resp = client
        .get_multiple_market_details(&[])
        .await
        .expect("should be Ok for empty");
    assert!(resp.market_details.is_empty());
}

#[tokio::test]
async fn get_multiple_market_details_more_than_50_returns_error() {
    let client = Client::try_new().expect("client construction should succeed");
    // Build 51 dummy EPICs
    let epics: Vec<String> = (0..51).map(|i| format!("EPIC{}", i)).collect();
    let err = client
        .get_multiple_market_details(&epics)
        .await
        .expect_err("should be Err");
    match err {
        AppError::InvalidInput(msg) => {
            assert!(msg.contains("maximum number of EPICs is 50"));
        }
        other => panic!("Unexpected error: {:?}", other),
    }
}

#[test]
fn client_try_new_succeeds() {
    // `try_new` is the environment convenience constructor and must not panic;
    // it returns the built client on a healthy TLS backend.
    let result = Client::try_new();
    assert!(result.is_ok(), "client try_new should succeed");
}

#[test]
fn test_client_with_config_uses_injected_base_url() {
    // The injected values differ from the crate defaults and from anything the
    // `IG_*` namespace or a `.env` file could plausibly hold, so seeing them on
    // the built client proves the config came from the caller, not the
    // environment. No env var is mutated: `set_var` is `unsafe` on edition 2024
    // and racy under the parallel test harness.
    let credentials = Credentials::new(
        "embedder-user".to_string(),
        "embedder-password".to_string(),
        "EMBEDDER-ACC".to_string(),
        "embedder-api-key".to_string(),
    );
    let config = Config {
        rest_api: RestApiConfig {
            base_url: "https://injected.example.invalid/gateway/deal".to_string(),
            timeout: 11,
        },
        ..Config::from_credentials(credentials)
    };

    let client = Client::with_config(config).expect("client with_config should succeed");

    assert_eq!(
        client.config().rest_api.base_url,
        "https://injected.example.invalid/gateway/deal"
    );
    assert_eq!(client.config().rest_api.timeout, 11);
    assert_eq!(client.config().credentials.username, "embedder-user");
    assert_eq!(client.config().credentials.account_id, "EMBEDDER-ACC");
}

#[test]
fn test_client_try_new_still_uses_environment_config() {
    // Back-compat: `try_new` keeps reading the environment / `.env` path and is
    // unaffected by the new injection constructor.
    let client = Client::try_new().expect("client try_new should succeed");
    assert_eq!(
        client.config().rest_api.base_url,
        Config::new().rest_api.base_url
    );
}

async fn mock_oauth_client(server: &wiremock::MockServer, account_id: &str) -> Client {
    use ig_client::application::config::RateLimiterConfig;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "clientId": "CLIENT",
            "accountId": account_id,
            "timezoneOffset": 0,
            "lightstreamerEndpoint": "https://example.invalid",
            "oauthToken": {
                "access_token": "ACCESS-TOK",
                "refresh_token": "REFRESH-TOK",
                "scope": "profile",
                "token_type": "Bearer",
                "expires_in": "3600"
            }
        })))
        .mount(server)
        .await;

    let mut cfg = Config::from_credentials(Credentials::new(
        "user".to_string(),
        "pass".to_string(),
        account_id.to_string(),
        "api-key".to_string(),
    ));
    cfg.rest_api.base_url = server.uri();
    cfg.api_version = Some(3);
    cfg.rate_limiter = RateLimiterConfig {
        max_requests: 100_000,
        period_seconds: 1,
        burst_size: 2_000,
    };
    Client::with_config(cfg).expect("mock client builds")
}

/// Regression for #139: query values containing `&`, `+`, `#`, `%`, `=`, spaces
/// and Unicode must be URL-encoded without injecting extra query parameters.
#[tokio::test]
async fn test_rest_query_encoding_preserves_special_characters_without_injection() {
    use ig_client::application::interfaces::account::AccountService;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let client = mock_oauth_client(&server, "ACC-ENC-1").await;

    let special_term = "S&P 500 #1 +100% = €";
    Mock::given(method("GET"))
        .and(path("/markets"))
        .and(query_param("searchTerm", special_term))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "markets": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let resp = client
        .search_markets(special_term)
        .await
        .expect("encoded searchTerm succeeds");
    assert!(resp.markets.is_empty());

    // Verify no extra injected query parameters were sent.
    let reqs = server.received_requests().await.unwrap_or_default();
    let market_req = reqs
        .iter()
        .find(|r| r.url.path() == "/markets")
        .expect("markets request recorded");
    let keys: Vec<String> = market_req
        .url
        .query_pairs()
        .map(|(k, _)| k.into_owned())
        .collect();
    assert_eq!(keys, vec!["searchTerm"]);

    // Verify `+01:00` timezone offset in history query stays `+01:00`, not space.
    let from = "2026-01-01T00:00:00+01:00";
    let to = "2026-01-02T00:00:00+01:00";
    Mock::given(method("GET"))
        .and(path("/history/activity"))
        .and(query_param("from", from))
        .and(query_param("to", to))
        .and(query_param("pageSize", "500"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "activities": [],
            "metadata": {"paging": {"next": null, "size": 0}}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let act = client
        .get_activity(from, to)
        .await
        .expect("encoded activity query succeeds");
    assert!(act.activities.is_empty());
}

/// Regression for #138: `get_transactions` must reject negative `totalPages`,
/// reject repeated/mismatched `pageNumber`, accept empty `totalPages == 0`, and
/// collect valid multi-page histories in order.
#[tokio::test]
async fn test_get_transactions_validates_pagination_and_bounds() {
    use ig_client::application::interfaces::account::AccountService;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // 1) Negative totalPages -> single request, typed error.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-TX-NEG").await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [],
                "metadata": {"size": 0, "pageData": {"pageNumber": 1, "pageSize": 200, "totalPages": -1}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(matches!(
            client.get_transactions("2026-01-01", "2026-01-02").await,
            Err(AppError::HistoryPagination { page_number: 1, .. })
        ));
    }

    // 2) Repeated pageNumber=1 on page 2 -> two requests, typed error.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-TX-REP").await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [],
                "metadata": {"size": 0, "pageData": {"pageNumber": 1, "pageSize": 200, "totalPages": 3}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [],
                "metadata": {"size": 0, "pageData": {"pageNumber": 1, "pageSize": 200, "totalPages": 3}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(matches!(
            client.get_transactions("2026-01-01", "2026-01-02").await,
            Err(AppError::HistoryPagination { page_number: 2, .. })
        ));
    }

    // 3) Empty history (totalPages == 0) -> Ok with 0 transactions.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-TX-EMPTY").await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [],
                "metadata": {"size": 0, "pageData": {"pageNumber": 1, "pageSize": 200, "totalPages": 0}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let resp = client
            .get_transactions("2026-01-01", "2026-01-02")
            .await
            .expect("empty history succeeds");
        assert!(resp.transactions.is_empty());
        assert_eq!(resp.metadata.page_data.total_pages, 0);
    }

    // 4) Valid two-page history -> both pages collected in order.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-TX-OK").await;
        let tx = |reference: &str| {
            serde_json::json!({
                "date": "2026-01-01",
                "dateUtc": "2026-01-01T10:00:00",
                "openDateUtc": "2026-01-01T09:00:00",
                "instrumentName": "FTSE 100",
                "period": "-",
                "profitAndLoss": "E10.00",
                "transactionType": "DEAL",
                "reference": reference,
                "openLevel": "8000",
                "closeLevel": "8010",
                "size": "1",
                "currency": "EUR",
                "cashTransaction": false
            })
        };
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [tx("REF-1")],
                "metadata": {"size": 1, "pageData": {"pageNumber": 1, "pageSize": 200, "totalPages": 2}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [tx("REF-2")],
                "metadata": {"size": 1, "pageData": {"pageNumber": 2, "pageSize": 200, "totalPages": 2}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let resp = client
            .get_transactions("2026-01-01", "2026-01-02")
            .await
            .expect("two-page history succeeds");
        let refs: Vec<&str> = resp
            .transactions
            .iter()
            .map(|t| t.reference.as_str())
            .collect();
        assert_eq!(refs, vec!["REF-1", "REF-2"]);
        assert_eq!(resp.metadata.page_data.page_number, 2);
    }

    // 5) Shrinking totalPages mid-traversal (3 -> 2) -> HistoryPagination error.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-TX-SHRINK").await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [],
                "metadata": {"size": 0, "pageData": {"pageNumber": 1, "pageSize": 200, "totalPages": 3}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [],
                "metadata": {"size": 0, "pageData": {"pageNumber": 2, "pageSize": 200, "totalPages": 2}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(matches!(
            client.get_transactions("2026-01-01", "2026-01-02").await,
            Err(AppError::HistoryPagination { page_number: 2, .. })
        ));
    }

    // 6) Zero-total empty response on page 2 after page 1 advertised 2 pages ->
    //    must fail with HistoryPagination rather than returning partial history.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-TX-ZERO2").await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [],
                "metadata": {"size": 0, "pageData": {"pageNumber": 1, "pageSize": 200, "totalPages": 2}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/history/transactions"))
            .and(query_param("pageNumber", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [],
                "metadata": {"size": 0, "pageData": {"pageNumber": 2, "pageSize": 200, "totalPages": 0}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(matches!(
            client.get_transactions("2026-01-01", "2026-01-02").await,
            Err(AppError::HistoryPagination { page_number: 2, .. })
        ));
    }
}

/// Regression for #139: `.` and `..` path segments must be rejected before
/// dispatch so `Url::path_segments_mut` cannot silently drop them and hit root.
#[tokio::test]
async fn test_dot_segments_rejected_before_dispatch() {
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let client = mock_oauth_client(&server, "ACC-DOT").await;

    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    assert!(matches!(
        client.get_market_navigation_node(".").await,
        Err(AppError::InvalidInput(_))
    ));
    assert!(matches!(
        client.get_market_navigation_node("..").await,
        Err(AppError::InvalidInput(_))
    ));
}

/// Regression for #139: verify exact wire paths for a single normal EPIC and
/// for a comma-separated list of EPICs.
#[tokio::test]
async fn test_wire_paths_for_normal_epic_and_comma_separated_list() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let client = mock_oauth_client(&server, "ACC-WIRE").await;

    Mock::given(method("GET"))
        .and(path("/markets"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "marketDetails": []
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/markets/IX.D.FTSE.DAILY.IP"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.failure.not-found"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let _ = client.get_market_details("IX.D.FTSE.DAILY.IP").await;
    let list_res = client
        .get_multiple_market_details(&[
            "IX.D.FTSE.DAILY.IP".to_string(),
            "IX.D.DAX.DAILY.IP".to_string(),
        ])
        .await;
    assert!(list_res.is_ok(), "list lookup succeeds: {list_res:?}");

    let received = server.received_requests().await.unwrap_or_default();
    let market_urls: Vec<String> = received
        .iter()
        .filter(|r| r.url.path().starts_with("/markets"))
        .map(|r| match r.url.query() {
            Some(q) => format!("{}?{}", r.url.path(), q),
            None => r.url.path().to_owned(),
        })
        .collect();
    assert_eq!(
        market_urls,
        vec![
            "/markets/IX.D.FTSE.DAILY.IP",
            "/markets?epics=IX.D.FTSE.DAILY.IP%2CIX.D.DAX.DAILY.IP",
        ]
    );
}

/// Regression for #131: unavailable `GET /marketnavigation` (HTTP 404 on IG Demo)
/// maps to `AppError::NotFound` without retrying, and `build_market_hierarchy`
/// propagates child 404 errors instead of returning a partial tree as `Ok`.
#[tokio::test]
async fn test_market_navigation_404_returns_not_found_and_child_404_fails_hierarchy() {
    use ig_client::application::market_hierarchy::build_market_hierarchy;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Root 404: single request, no retry, typed `AppError::NotFound`.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-NAV-ROOT").await;
        Mock::given(method("GET"))
            .and(path("/marketnavigation"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorCode": "error.public-api.failure.not-found"
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(matches!(
            client.get_market_navigation().await,
            Err(AppError::NotFound)
        ));
    }

    // Successful root + failing child 404 -> `build_market_hierarchy` returns Err.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-NAV-CHILD").await;
        Mock::given(method("GET"))
            .and(path("/marketnavigation"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "nodes": [{"id": "child-1", "name": "Indices"}],
                "markets": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/marketnavigation/child-1"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorCode": "error.public-api.failure.not-found"
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(matches!(
            build_market_hierarchy(&client, None, 0).await,
            Err(AppError::NotFound)
        ));
    }
}

/// Regression for #138: `get_costs_history` collects valid multi-page responses
/// in order and rejects a changing `totalPages` mid-traversal.
#[tokio::test]
async fn test_get_costs_history_validates_two_pages_and_shrinking_total() {
    use ig_client::application::interfaces::costs::CostsService;
    use wiremock::matchers::{method, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let entry = |quote_ref: &str| {
        serde_json::json!({
            "type": "TRADE",
            "date": "2026-01-01T10:00:00Z",
            "instrumentName": "FTSE 100",
            "epic": "IX.D.FTSE.DAILY.IP",
            "indicativeQuoteReference": quote_ref
        })
    };

    // 1) Valid two-page costs history -> both pages collected in order.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-COSTS-OK").await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/indicativecostsandcharges/history/from/.+/to/.+$"))
            .and(query_param("pageNumber", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "pagination": {"pageSize": 200, "pageNumber": 1, "totalPages": 2, "totalElements": 2},
                "costsAndChargesHistory": [entry("Q-1")]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/indicativecostsandcharges/history/from/.+/to/.+$"))
            .and(query_param("pageNumber", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "pagination": {"pageSize": 200, "pageNumber": 2, "totalPages": 2, "totalElements": 2},
                "costsAndChargesHistory": [entry("Q-2")]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let resp = client
            .get_costs_history("2026-01-01T00:00:00", "2026-01-02T00:00:00")
            .await
            .expect("two-page costs history succeeds");
        let refs: Vec<Option<&str>> = resp
            .costs_and_charges_history
            .iter()
            .map(|e| e.indicative_quote_reference.as_deref())
            .collect();
        assert_eq!(refs, vec![Some("Q-1"), Some("Q-2")]);
        assert_eq!(resp.pagination.page_number, 2);
    }

    // 2) Changing totalPages on page 2 (3 -> 2) -> HistoryPagination error.
    {
        let server = MockServer::start().await;
        let client = mock_oauth_client(&server, "ACC-COSTS-SHRINK").await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/indicativecostsandcharges/history/from/.+/to/.+$"))
            .and(query_param("pageNumber", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "pagination": {"pageSize": 200, "pageNumber": 1, "totalPages": 3, "totalElements": 3},
                "costsAndChargesHistory": [entry("Q-1")]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/indicativecostsandcharges/history/from/.+/to/.+$"))
            .and(query_param("pageNumber", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "pagination": {"pageSize": 200, "pageNumber": 2, "totalPages": 2, "totalElements": 2},
                "costsAndChargesHistory": [entry("Q-2")]
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(matches!(
            client
                .get_costs_history("2026-01-01T00:00:00", "2026-01-02T00:00:00")
                .await,
            Err(AppError::HistoryPagination { page_number: 2, .. })
        ));
    }
}
