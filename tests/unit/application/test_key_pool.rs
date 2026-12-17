//! Acceptance tests for the API key pool.
//!
//! The pool exists because IG meters its non-trading allowance per API key. The
//! properties asserted here are the ones that make that worth having: work is
//! spread *before* a key is rejected, one sent request costs exactly one token,
//! and the errors that do not belong to a key never burn another one.
//!
//! Driven against a `wiremock::MockServer`, which records the `X-IG-API-KEY` of
//! every request and so shows which key served what.

use ig_client::application::config::{
    Config, Credentials, DatabaseConfig, RateLimiterConfig, RestApiConfig, WebSocketConfig,
};
use ig_client::application::http::HttpClient;
use ig_client::application::rate_limiter::{RateLimitClass, RateLimiter};
use ig_client::error::AppError;
use ig_client::model::retry::RetryConfig;
use serde::Deserialize;
use std::time::{Duration, Instant};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Hands each test its own account id, so the per-account budget does not leak
/// between tests running in the same process.
static ACCOUNT_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Minimal DTO for the mock endpoint; the tests care about the traffic, not the
/// payload.
#[derive(Debug, Deserialize)]
struct Dummy {
    #[allow(dead_code)]
    ok: bool,
}

/// Builds a config whose `api_key` is the comma-separated pool under test.
///
/// Budgets here count the login too: a key's session and its data requests
/// share one limiter, because IG meters both against the same per-key
/// allowance. So "one data request" on a fresh key costs two tokens — one for
/// `/session`, one for the data — and the tests size `max_requests`
/// accordingly.
fn pool_config(base_url: &str, keys: &str, max_requests: u32, period_seconds: u64) -> Config {
    pool_config_burst(base_url, keys, max_requests, period_seconds, max_requests)
}

/// Same as [`pool_config`] with an explicit burst size.
///
/// The burst is the bucket's capacity, so it decides how many tokens can be
/// held at once: with a burst of 1 a key can never have a login and a data
/// request ready together, no matter how large the per-period budget is.
fn pool_config_burst(
    base_url: &str,
    keys: &str,
    max_requests: u32,
    period_seconds: u64,
    burst_size: u32,
) -> Config {
    Config {
        credentials: Credentials {
            username: "fake-user".to_string(),
            password: "fake-pass".to_string(),
            // The account budget is shared per process *and per account*, which
            // is the point of it — but it also means two tests sharing an
            // account id would steal each other's tokens while running in
            // parallel. Each config gets its own account unless a test pins one.
            account_id: format!(
                "TEST-{}",
                ACCOUNT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            api_key: keys.to_string(),
            client_token: None,
            account_token: None,
        },
        rest_api: RestApiConfig {
            base_url: base_url.to_string(),
            timeout: 30,
        },
        websocket: WebSocketConfig {
            url: "wss://example.invalid".to_string(),
            reconnect_interval: 5,
        },
        database: DatabaseConfig {
            url: "postgres://localhost/none".to_string(),
            max_connections: 1,
        },
        rate_limiter: RateLimiterConfig {
            max_requests,
            period_seconds,
            burst_size,
        },
        sleep_hours: 1,
        page_size: 20,
        days_to_look_back: 7,
        api_version: Some(3),
    }
}

/// Mounts a `/session` endpoint that always authenticates.
async fn mount_login_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "clientId": "FAKE-CLIENT-1",
            "accountId": "ABC12",
            "timezoneOffset": 1,
            "lightstreamerEndpoint": "https://example.invalid",
            "oauthToken": {
                "access_token": "FAKE-ACCESS",
                "refresh_token": "FAKE-REFRESH",
                "scope": "profile",
                "token_type": "Bearer",
                "expires_in": "600"
            }
        })))
        .mount(server)
        .await;
}

/// Mounts the data endpoint used by every test, always succeeding.
async fn mount_data_ok(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(server)
        .await;
}

/// The `X-IG-API-KEY` of every `/data` request the server received, in order.
async fn keys_used(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/data")
        .map(|r| {
            r.headers
                .get("X-IG-API-KEY")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// Two keys with one token each: both requests go out at once, on different
/// keys. A pool that waited for the first key instead of moving to the second
/// would serialise them.
#[tokio::test]
async fn test_pool_two_keys_first_two_requests_use_distinct_keys_immediately() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    // Capacity for exactly a login plus one data request per key, so a second
    // data request on the same key would have to wait for a refill.
    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 2, 60, 2))
        .expect("client builds");

    let started = Instant::now();
    client.get::<Dummy>("/data", Some(1)).await.expect("first");
    client.get::<Dummy>("/data", Some(1)).await.expect("second");
    let elapsed = started.elapsed();

    let used = keys_used(&server).await;
    assert_eq!(used.len(), 2, "both requests were sent");
    assert_ne!(used[0], used[1], "the two requests used different keys");
    // Neither request waited on a *key* refill, which is 60 s here. Four
    // physical requests (two logins, two data) still pass the account gate at
    // one per two seconds, so the floor is around six seconds, not zero.
    assert!(
        elapsed < Duration::from_secs(20),
        "neither request waited on a key refill, took {elapsed:?}"
    );
}

/// The third request has no token anywhere, so it must wait for a refill. With
/// a 60 s period and one token per key, it cannot complete quickly.
#[tokio::test]
async fn test_pool_third_request_waits_for_the_first_refill() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    // Login plus exactly one data request per key; nothing left for a third.
    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 2, 60, 2))
        .expect("client builds");

    client.get::<Dummy>("/data", Some(1)).await.expect("first");
    client.get::<Dummy>("/data", Some(1)).await.expect("second");

    // Both buckets are empty now; the third must block rather than be sent.
    let third = tokio::time::timeout(
        Duration::from_millis(300),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await;

    assert!(third.is_err(), "the third request waited for a refill");
    assert_eq!(
        keys_used(&server).await.len(),
        2,
        "no third request reached the server while waiting"
    );
}

/// One sent request costs exactly one token.
///
/// This is the reserve-then-wait bug made visible: selection took a cell with
/// `check()` and the send took another with `until_ready()`, so every request
/// cost two and the effective rate was half the configured one. Counted
/// directly on the bucket rather than by timing, so the assertion is exact.
#[tokio::test]
async fn test_send_with_reservation_consumes_exactly_one_token() {
    let server = MockServer::start().await;
    mount_data_ok(&server).await;

    // Three tokens available at once, none refilling during the test.
    let limiter = RateLimiter::new(&RateLimiterConfig {
        max_requests: 3,
        period_seconds: 600,
        burst_size: 3,
    });

    // Reserve as the pool does, then send saying the token is already held.
    assert!(limiter.try_reserve(RateLimitClass::NonTrading), "token 1");
    let response = ig_client::application::http::make_http_request_reserved(
        &reqwest::Client::new(),
        &limiter,
        reqwest::Method::GET,
        &format!("{}/data", server.uri()),
        vec![],
        &None::<()>,
        RetryConfig {
            max_retry_count: Some(0),
            retry_delay_secs: Some(0),
        },
        true,
    )
    .await;
    assert!(response.is_ok(), "the request was sent");

    // Two of the three tokens must remain: the send spent none of its own.
    assert!(
        limiter.try_reserve(RateLimitClass::NonTrading),
        "second token still available"
    );
    assert!(
        limiter.try_reserve(RateLimitClass::NonTrading),
        "third token still available - the send did not take a second one"
    );
    assert!(
        !limiter.try_reserve(RateLimitClass::NonTrading),
        "and the budget is now genuinely spent"
    );
}

/// A failed login must cost only the login request. If the data token were
/// reserved first, it would be spent on a request that is never sent.
#[tokio::test]
async fn test_pool_failed_login_does_not_consume_a_data_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.invalid-details"
        })))
        .mount(&server)
        .await;
    mount_data_ok(&server).await;

    // Capacity for the failed login, the retried login and one data request. If
    // the failed attempt also took a data token, the budget would not cover the
    // request that follows it.
    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a", 3, 60, 3))
        .expect("client builds");

    let failed = client.get::<Dummy>("/data", Some(1)).await;
    assert!(failed.is_err(), "the request fails because login fails");
    assert!(
        keys_used(&server).await.is_empty(),
        "no data request was sent"
    );

    // The token survived the failed login, so a working login can spend it now
    // without waiting for a refill.
    server.reset().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let started = Instant::now();
    let second = tokio::time::timeout(
        Duration::from_secs(5),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await;
    assert!(
        second.is_ok(),
        "the data token was not spent by the failed login, waited {:?}",
        started.elapsed()
    );
}

/// Concurrent requests spread over the pool instead of stacking on the first
/// key. Without the round-robin cursor every caller starts its scan at index 0.
#[tokio::test]
async fn test_pool_concurrent_requests_spread_across_keys() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client = std::sync::Arc::new(
        HttpClient::new_lazy(pool_config_burst(
            &server.uri(),
            "key-a,key-b,key-c,key-d",
            2,
            60,
            2,
        ))
        .expect("client builds"),
    );

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            client
                .get::<Dummy>("/data", Some(1))
                .await
                .map(|_: Dummy| ())
        }));
    }
    for task in tasks {
        let _ = task.await;
    }

    let mut used = keys_used(&server).await;
    used.sort();
    used.dedup();
    assert_eq!(
        used.len(),
        4,
        "four concurrent requests used four distinct keys, got {used:?}"
    );
}

/// When every key is empty the pool waits on all of them and takes whichever
/// refills first, rather than parking on an arbitrary one. Key B refills in 1 s
/// while key A would need 60 s, so the wait must be the short one.
#[tokio::test]
async fn test_rate_limiter_waits_for_the_key_that_refills_first() {
    let slow = RateLimiter::new(&RateLimiterConfig {
        max_requests: 1,
        period_seconds: 60,
        burst_size: 1,
    });
    let fast = RateLimiter::new(&RateLimiterConfig {
        max_requests: 1,
        period_seconds: 1,
        burst_size: 1,
    });

    // Drain both buckets.
    assert!(slow.try_reserve(RateLimitClass::NonTrading));
    assert!(fast.try_reserve(RateLimitClass::NonTrading));

    let started = Instant::now();
    let waits: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> = vec![
        Box::pin(async move { slow.reserve(RateLimitClass::NonTrading).await }),
        Box::pin(async move { fast.reserve(RateLimitClass::NonTrading).await }),
    ];
    let (_, _, _) = futures::future::select_all(waits).await;

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the wait ended on the fast bucket, took {:?}",
        started.elapsed()
    );
}

/// A per-key allowance rejection moves to another key straight away, and the
/// request succeeds there.
#[tokio::test]
async fn test_pool_api_key_allowance_rotates_immediately() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;

    // First data call is rejected for the key's allowance; the retry on the
    // other key succeeds.
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-api-key-allowance"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config(&server.uri(), "key-a,key-b", 5, 1))
        .expect("client builds");

    let result = client.get::<Dummy>("/data", Some(1)).await;
    assert!(result.is_ok(), "the request succeeded on another key");

    let used = keys_used(&server).await;
    assert_eq!(used.len(), 2, "one rejection plus one success");
    assert_ne!(used[0], used[1], "the retry went to a different key");
}

/// The account-wide allowance belongs to the account every key authenticates,
/// so it must surface as its own error without spending a second key.
#[tokio::test]
async fn test_pool_account_allowance_does_not_rotate() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-account-allowance"
        })))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config(&server.uri(), "key-a,key-b", 5, 1))
        .expect("client builds");

    let err = client
        .get::<Dummy>("/data", Some(1))
        .await
        .expect_err("account allowance is an error");
    assert!(
        matches!(err, AppError::AccountAllowanceExceeded),
        "got {err:?}"
    );

    let used = keys_used(&server).await;
    assert!(
        used.iter().collect::<std::collections::HashSet<_>>().len() <= 1,
        "the account allowance did not burn a second key, used {used:?}"
    );
}

/// Trading traffic stays pinned to one key: the trading allowance is metered
/// against the account, so rotating buys nothing and would scatter order
/// traffic over sessions.
#[tokio::test]
async fn test_pool_trading_allowance_does_not_rotate() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    Mock::given(method("POST"))
        .and(path("/positions/otc"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-account-trading-allowance"
        })))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config(&server.uri(), "key-a,key-b", 5, 1))
        .expect("client builds");

    let err = client
        .post::<_, Dummy>("/positions/otc", serde_json::json!({}), Some(2))
        .await
        .expect_err("trading allowance is an error");
    assert!(
        matches!(err, AppError::TradingAllowanceExceeded),
        "got {err:?}"
    );

    let orders: Vec<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/positions/otc")
        .map(|r| {
            r.headers
                .get("X-IG-API-KEY")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(orders.len(), 1, "the order was sent once, got {orders:?}");
}

/// A single key behaves exactly as before the pool existed: requests go out on
/// that key, paced by its budget.
#[tokio::test]
async fn test_pool_single_key_keeps_previous_behaviour() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client =
        HttpClient::new_lazy(pool_config(&server.uri(), "only-key", 5, 1)).expect("client builds");

    client.get::<Dummy>("/data", Some(1)).await.expect("first");
    client.get::<Dummy>("/data", Some(1)).await.expect("second");

    let used = keys_used(&server).await;
    assert_eq!(used, vec!["only-key".to_string(), "only-key".to_string()]);
}

/// A per-key allowance rejection *during login* rotates at once, instead of
/// spending three backoffs on a key that has already said it is empty.
#[tokio::test]
async fn test_pool_key_allowance_during_login_rotates_without_backoff() {
    let server = MockServer::start().await;

    // The first login attempt is refused for the key's allowance; the next one
    // succeeds. If the client retried the same key, this test would take the
    // backoff (tens of seconds) instead of finishing immediately.
    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-api-key-allowance"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 4, 60, 4))
        .expect("client builds");

    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await;

    assert!(
        matches!(result, Ok(Ok(_))),
        "the request succeeded on another key, got {result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "no backoff was paid on the refused key, took {:?}",
        started.elapsed()
    );

    let used = keys_used(&server).await;
    assert_eq!(used.len(), 1, "exactly one data request was sent");
}

/// Two consecutive trading calls use the same slot. Order traffic is metered
/// against the account, so spreading it buys nothing and would scatter a
/// position's requests over sessions a reconciliation then has to match up.
#[tokio::test]
async fn test_pool_consecutive_trading_requests_use_the_same_slot() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    Mock::given(method("POST"))
        .and(path("/positions/otc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config_burst(
        &server.uri(),
        "key-a,key-b,key-c",
        20,
        1,
        20,
    ))
    .expect("client builds");

    for _ in 0..2 {
        client
            .post::<_, Dummy>("/positions/otc", serde_json::json!({}), Some(2))
            .await
            .expect("order accepted");
    }

    let orders: Vec<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/positions/otc")
        .map(|r| {
            r.headers
                .get("X-IG-API-KEY")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        })
        .collect();

    assert_eq!(orders.len(), 2, "both orders were sent");
    assert_eq!(
        orders[0], orders[1],
        "both used the same key, got {orders:?}"
    );
}

/// Serving one request must not authenticate the whole pool. With a burst of 1
/// a key holds at most one token, so a selection that probes every key with
/// `get_session` would log every one of them in.
#[tokio::test]
async fn test_pool_first_request_does_not_authenticate_every_key() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(
        &server.uri(),
        "key-a,key-b,key-c,key-d,key-e",
        10,
        1,
        1,
    ))
    .expect("client builds");

    client.get::<Dummy>("/data", Some(1)).await.expect("first");

    let logins = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/session")
        .count();

    // One login for the key that serves it. A second is possible when that key
    // turns out to have no token and the wait is won by another key, but the
    // pool must never authenticate all five to serve one request.
    assert!(
        logins <= 2,
        "one request did not authenticate the pool, got {logins} logins"
    );
}

/// When IG refuses the last key too, that key is marked as well: the pool must
/// not hand the next request straight back to a key that has just said it is
/// empty.
#[tokio::test]
async fn test_pool_last_key_is_also_marked_on_allowance() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-api-key-allowance"
        })))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 1, 20))
        .expect("client builds");

    let err = client
        .get::<Dummy>("/data", Some(1))
        .await
        .expect_err("every key refused");
    assert!(
        matches!(err, AppError::ApiKeyAllowanceExceeded),
        "got {err:?}"
    );

    let after_first = keys_used(&server).await.len();
    assert_eq!(after_first, 2, "both keys were tried once");

    // Both are now in cooldown, so a second call must not send anything more
    // while it waits for one of them to come back.
    let second = tokio::time::timeout(
        Duration::from_millis(300),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await;
    assert!(second.is_err(), "the second call waited on the cooldown");
    assert_eq!(
        keys_used(&server).await.len(),
        after_first,
        "no request was sent to a key still in cooldown"
    );
}

/// The account allowance is spent for every key at once, so retrying it only
/// burns more of an allowance that is already gone: exactly one request.
#[tokio::test]
async fn test_account_allowance_sends_exactly_one_request() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-account-allowance"
        })))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a", 20, 1, 20))
        .expect("client builds");

    let err = client
        .get::<Dummy>("/data", Some(1))
        .await
        .expect_err("account allowance is an error");
    assert!(
        matches!(err, AppError::AccountAllowanceExceeded),
        "got {err:?}"
    );
    assert_eq!(
        keys_used(&server).await.len(),
        1,
        "one request, no retries against an exhausted account budget"
    );
}

/// An expired OAuth token on a key other than the first refreshes *that* key's
/// session. Refreshing slot 0 instead would replay the same rejected token.
#[tokio::test]
async fn test_pool_oauth_refresh_targets_the_failing_slot() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;

    // First data call is answered with an invalidated OAuth token, the next one
    // succeeds. Two keys with one data token each force the first call onto one
    // key and make the replay observable.
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.oauth-token-invalid"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 1, 20))
        .expect("client builds");

    let result = client.get::<Dummy>("/data", Some(1)).await;
    assert!(result.is_ok(), "the replay succeeded, got {result:?}");

    let used = keys_used(&server).await;
    assert_eq!(used.len(), 2, "the rejected call plus its replay");
    assert_eq!(
        used[0], used[1],
        "the replay stayed on the key whose token was refreshed, got {used:?}"
    );
}

/// Every request the server received, whatever its path.
///
/// The account budget is charged per *physical* request, so counting only
/// `/data` would miss the logins, refreshes and retries it also has to pay for.
async fn all_requests(server: &MockServer) -> usize {
    server.received_requests().await.unwrap_or_default().len()
}

/// The account ceiling caps everything the process sends, logins included.
///
/// Ten keys with a generous per-key budget would otherwise pace ten times what
/// the account allows.
#[tokio::test]
async fn test_account_budget_caps_every_physical_request() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let keys: Vec<String> = (0..10).map(|i| format!("key-{i}")).collect();
    let client = HttpClient::new_lazy(pool_config_burst(
        &server.uri(),
        &keys.join(","),
        100,
        60,
        100,
    ))
    .expect("client builds");

    for _ in 0..40 {
        if tokio::time::timeout(
            Duration::from_millis(50),
            client.get::<Dummy>("/data", Some(1)),
        )
        .await
        .is_err()
        {
            break;
        }
    }

    let total = all_requests(&server).await;
    assert!(
        total <= 30,
        "the account ceiling capped every request, not just the data ones: {total} sent"
    );
    assert!(total > 0, "the pool still served requests");
}

/// Logins draw on the account budget too. Ten keys logging in cannot exceed the
/// ceiling just because each one has its own key budget.
#[tokio::test]
async fn test_account_budget_covers_logins() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let keys: Vec<String> = (0..10).map(|i| format!("key-{i}")).collect();
    // Per-key burst of 1 forces a login on many keys, so most of the traffic
    // here is `/session` rather than `/data`.
    let client = HttpClient::new_lazy(pool_config_burst(
        &server.uri(),
        &keys.join(","),
        100,
        60,
        1,
    ))
    .expect("client builds");

    for _ in 0..40 {
        if tokio::time::timeout(
            Duration::from_millis(50),
            client.get::<Dummy>("/data", Some(1)),
        )
        .await
        .is_err()
        {
            break;
        }
    }

    let total = all_requests(&server).await;
    let logins = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/session")
        .count();

    assert!(logins > 0, "the test exercised the login path");
    assert!(
        total <= 30,
        "logins and data together stayed under the ceiling: {total} sent ({logins} logins)"
    );
}

/// Retries pay the account budget as well: each attempt is a request IG counts.
#[tokio::test]
async fn test_account_budget_covers_retries() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    // A persistently failing endpoint, so the client exhausts its retry budget.
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a", 100, 60, 100))
        .expect("client builds");

    let before = all_requests(&server).await;
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await;
    let sent = all_requests(&server).await - before;

    // Whatever the retry budget allows, the account limiter is a burst of one
    // per two seconds, so a burst of attempts cannot slip through untimed.
    assert!(
        sent <= 2,
        "each retry waited on the account budget, {sent} attempts went out at once"
    );
}

/// `HttpClient::new` logs in on the first key that accepts it. One spent key
/// must not throw away a pool whose other keys are fine.
#[tokio::test]
async fn test_new_rotates_when_the_first_key_is_exhausted() {
    let server = MockServer::start().await;

    // The first login is refused for that key's allowance; the next succeeds.
    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-api-key-allowance"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_login_ok(&server).await;

    let client = tokio::time::timeout(
        Duration::from_secs(10),
        HttpClient::new(pool_config_burst(&server.uri(), "key-a,key-b", 20, 1, 20)),
    )
    .await;

    assert!(
        matches!(client, Ok(Ok(_))),
        "construction rotated to the second key, got {:?}",
        client.as_ref().map(std::result::Result::is_ok)
    );

    let logins = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/session")
        .count();
    assert_eq!(
        logins, 2,
        "the refused key was not retried, the next one was"
    );

    // Construction succeeding is not enough: the client must have *adopted* the
    // key that authenticated. Trading is pinned to the primary slot, so an order
    // shows which key that is - and it must not be the exhausted one.
    let client = client.expect("timeout").expect("client built");
    Mock::given(method("POST"))
        .and(path("/positions/otc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;
    client
        .post::<_, Dummy>("/positions/otc", serde_json::json!({}), Some(2))
        .await
        .expect("order accepted");

    let order_key = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/positions/otc")
        .filter_map(|r| {
            r.headers
                .get("X-IG-API-KEY")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        })
        .next_back()
        .expect("an order was sent");
    assert_eq!(
        order_key, "key-b",
        "trading uses the key that authenticated, not the exhausted one"
    );
}

/// The account bucket is one flat budget: market data and historical prices
/// draw on the same 30/min, instead of getting 30 each.
#[tokio::test]
async fn test_account_budget_is_shared_between_data_and_history() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;
    Mock::given(method("GET"))
        .and(path("/prices/EPIC"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    // Account id keys the shared bucket; a unique one keeps this test
    // independent of the others running in the same process.
    let mut config = pool_config_burst(&server.uri(), "key-hist", 100, 60, 100);
    config.credentials.account_id = "SHARED-BUDGET-TEST".to_string();
    let client = HttpClient::new_lazy(config).expect("client builds");

    // Alternate the two classes over a fixed window. The account bucket refills
    // one token every two seconds, so a shared bucket lets about three requests
    // through in six seconds; two separate buckets would let through roughly
    // twice that, since each class would refill on its own.
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut i = 0;
    while Instant::now() < deadline {
        let endpoint = if i % 2 == 0 { "/data" } else { "/prices/EPIC" };
        if tokio::time::timeout(
            Duration::from_secs(3),
            client.get::<Dummy>(endpoint, Some(1)),
        )
        .await
        .is_err()
        {
            break;
        }
        i += 1;
    }

    let total = all_requests(&server).await;
    assert!(
        i >= 2,
        "the window exercised both classes, only {i} calls made"
    );
    assert!(
        total <= 5,
        "history and market data shared one account budget: {total} requests in six seconds"
    );
}

/// A single key keeps failing construction: rotation must not turn a real
/// authentication failure into a silent success.
#[tokio::test]
async fn test_new_fails_when_no_key_can_authenticate() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-api-key-allowance"
        })))
        .mount(&server)
        .await;

    let client = tokio::time::timeout(
        Duration::from_secs(10),
        HttpClient::new(pool_config_burst(&server.uri(), "key-a,key-b", 20, 1, 20)),
    )
    .await;

    match client {
        Ok(Err(AppError::ApiKeyAllowanceExceeded)) => {}
        other => panic!(
            "expected ApiKeyAllowanceExceeded, got {:?}",
            other.map(|r| r.is_ok())
        ),
    }
}

/// The lazy path settles the primary too.
///
/// `Client::try_new` and `Client::with_config` build lazily, so the first login
/// happens when a request arrives rather than at construction. If the first key
/// is refused then, the primary has to move with it — otherwise trading and
/// streaming keep pointing at the key that could not authenticate.
#[tokio::test]
async fn test_lazy_client_moves_the_primary_to_the_key_that_authenticates() {
    let server = MockServer::start().await;

    // key-a is refused at login; key-b authenticates.
    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-api-key-allowance"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;
    Mock::given(method("POST"))
        .and(path("/positions/otc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 1, 20))
        .expect("client builds");

    // A non-trading read triggers the first login and the rotation.
    client
        .get::<Dummy>("/data", Some(1))
        .await
        .expect("read served");

    // Trading pins to the primary. It must have followed the rotation.
    client
        .post::<_, Dummy>("/positions/otc", serde_json::json!({}), Some(2))
        .await
        .expect("order accepted");

    let order_key = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/positions/otc")
        .filter_map(|r| {
            r.headers
                .get("X-IG-API-KEY")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        })
        .next_back()
        .expect("an order was sent");
    assert_eq!(
        order_key, "key-b",
        "the primary followed the key that authenticated on the lazy path"
    );
}

/// A fallback that was *already authenticated* also takes over as primary.
///
/// The first selection pass returns a key that holds both a session and a
/// token, which is the common case once the pool is warm. Promoting only in the
/// second pass left trading and streaming pointing at a primary IG had just
/// refused, because a warm fallback never needs to log in and so never reaches
/// that pass.
#[tokio::test]
async fn test_ready_fallback_becomes_primary_after_the_primary_is_refused() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    // A tight per-key budget is what makes the second key get used at all: with
    // spare capacity the pool keeps serving from the first, which is correct but
    // leaves the fallback cold and the first pass untested.
    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 4, 10, 2))
        .expect("client builds");

    // Warm both keys with no refusals at all, so each holds a session and the
    // selection below resolves entirely in the first pass.
    let mut logins = 0;
    for _ in 0..8 {
        let _ = client.get::<Dummy>("/data", Some(1)).await;
        logins = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/session")
            .count();
        if logins >= 2 {
            break;
        }
    }
    assert_eq!(logins, 2, "both keys authenticated during the warm-up");

    // Only now start refusing key-a, the initial primary. Resetting first keeps
    // the 403 ahead of the catch-all data mock; the sessions live in the client
    // and survive it.
    server.reset().await;
    mount_login_ok(&server).await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .and(wiremock::matchers::header("X-IG-API-KEY", "key-a"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-api-key-allowance"
        })))
        .mount(&server)
        .await;
    mount_data_ok(&server).await;
    Mock::given(method("POST"))
        .and(path("/positions/otc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    // Drive reads until key-a is refused and the pool falls back to key-b,
    // which is already authenticated - so this resolves in the first pass.
    for _ in 0..4 {
        let _ = client.get::<Dummy>("/data", Some(1)).await;
    }

    // Trading pins to the primary, so the order shows where the primary is.
    client
        .post::<_, Dummy>("/positions/otc", serde_json::json!({}), Some(2))
        .await
        .expect("order accepted");

    let order_key = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/positions/otc")
        .filter_map(|r| {
            r.headers
                .get("X-IG-API-KEY")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        })
        .next_back()
        .expect("an order was sent");

    assert_eq!(
        order_key, "key-b",
        "trading followed the primary onto the key IG did not refuse"
    );
}

/// A **v2** pool refuses the switch: each key keeps the account in its own
/// session, so applying it would cost one request per key, and applying it to
/// one slot would leave the rest answering for the previous account.
#[tokio::test]
async fn test_v2_switch_account_is_refused_with_a_key_pool() {
    let server = MockServer::start().await;
    mount_v2_login(&server, "BS0Y3").await;

    let client = HttpClient::new_lazy(v2_config(&server.uri(), "key-a,key-b", "BS0Y3"))
        .expect("client builds");

    let err = client
        .switch_account("OTHER", Some(false))
        .await
        .expect_err("switching is refused for a v2 pool");
    assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");

    let switches = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/session" && r.method == wiremock::http::Method::PUT)
        .count();
    assert_eq!(switches, 0, "no key was switched behind the others' backs");
}

/// A **v3** pool switches freely: the account is per request, so there is
/// nothing per-key to keep consistent and no request to spend.
#[tokio::test]
async fn test_v3_switch_account_is_allowed_with_a_key_pool() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 1, 20))
        .expect("client builds");

    let before = server.received_requests().await.unwrap_or_default().len();
    client
        .switch_account("BSI1I", None)
        .await
        .expect("v3 pools switch freely");
    let after = server.received_requests().await.unwrap_or_default().len();

    assert_eq!(after, before, "the switch cost no HTTP request");
}

/// A single v2 key is not stopped by the pool guard.
#[tokio::test]
async fn test_v2_switch_account_works_with_one_key() {
    let server = MockServer::start().await;
    mount_v2_login(&server, "BS0Y3").await;
    mount_v2_switch(&server, 200).await;

    let client =
        HttpClient::new_lazy(v2_config(&server.uri(), "only-key", "BS0Y3")).expect("client builds");

    client
        .switch_account("BSI1I", Some(false))
        .await
        .expect("a single v2 key switches");
}
/// A v2 session that IG has invalidated is re-authenticated, not reused.
///
/// This is what wedged `ig-categories` in production: IG kills CST /
/// X-SECURITY-TOKEN when the account is switched or the same account logs in
/// elsewhere, and answers 401 with nothing the client can pattern-match. The
/// local clock still considered the session valid — v2 lasts six hours — so
/// nothing refreshed it, and every cycle replayed the dead token forever
/// without ever trying to log in again.
#[tokio::test]
async fn test_invalidated_v2_session_is_reauthenticated_and_replayed() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;

    // The first data call is rejected as unauthorized, with a body that carries
    // no OAuth marker - exactly what a killed v2 session looks like.
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.client-token-invalid"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a", 20, 1, 20))
        .expect("client builds");

    let result = client.get::<Dummy>("/data", Some(1)).await;
    assert!(
        result.is_ok(),
        "the request succeeded after re-authenticating, got {result:?}"
    );

    let requests = server.received_requests().await.unwrap_or_default();
    let logins = requests
        .iter()
        .filter(|r| r.url.path() == "/session")
        .count();
    let data = requests.iter().filter(|r| r.url.path() == "/data").count();
    assert_eq!(data, 2, "the rejected call plus its replay");
    assert!(
        logins >= 2,
        "the rejection triggered a fresh login, saw {logins}"
    );
}

/// A 401 that keeps coming back fails after exactly one replay, rather than
/// looping between re-authentication and rejection.
#[tokio::test]
async fn test_persistent_401_replays_once_and_then_fails() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.client-token-invalid"
        })))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a", 20, 1, 20))
        .expect("client builds");

    let err = tokio::time::timeout(
        Duration::from_secs(20),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await
    .expect("no infinite loop")
    .expect_err("a permanent 401 still fails");
    assert!(matches!(err, AppError::Unauthorized), "got {err:?}");

    let data = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/data")
        .count();
    assert_eq!(data, 2, "one replay only, got {data} attempts");
}

/// A v2 config: CST / X-SECURITY-TOKEN instead of OAuth.
fn v2_config(base_url: &str, keys: &str, account: &str) -> Config {
    let mut config = pool_config_burst(base_url, keys, 40, 1, 40);
    config.api_version = Some(2);
    config.credentials.account_id = account.to_string();
    config
}

/// Mounts a v2 `/session` login that hands out CST / X-SECURITY-TOKEN and
/// reports `default_account` as the logged-in account.
async fn mount_v2_login(server: &MockServer, default_account: &str) {
    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("CST", "cst-token")
                .insert_header("X-SECURITY-TOKEN", "xst-original")
                .set_body_json(serde_json::json!({
                    "accountType": "CFD",
                    "accountInfo": {
                        "balance": 10000.0,
                        "deposit": 2000.0,
                        "profitLoss": 150.5,
                        "available": 8000.0
                    },
                    "currencyIsoCode": "EUR",
                    "currencySymbol": "E",
                    "currentAccountId": default_account,
                    "lightstreamerEndpoint": "https://example.invalid",
                    "accounts": [{
                        "accountId": default_account,
                        "accountName": "Default",
                        "preferred": true,
                        "accountType": "CFD"
                    }],
                    "clientId": "CLIENT-1",
                    "timezoneOffset": 1,
                    "hasActiveDemoAccounts": true,
                    "hasActiveLiveAccounts": false,
                    "trailingStopsEnabled": false,
                    "reroutingEnvironment": null,
                    "dealingEnabled": true
                })),
        )
        .mount(server)
        .await;
}

/// Mounts the `PUT /session` account switch, re-issuing X-SECURITY-TOKEN the way
/// IG does.
async fn mount_v2_switch(server: &MockServer, status: u16) {
    let template = if status == 200 {
        ResponseTemplate::new(200)
            .insert_header("X-SECURITY-TOKEN", "xst-after-switch")
            .set_body_json(serde_json::json!({
                "trailingStopsEnabled": false,
                "dealingEnabled": true,
                "hasActiveDemoAccounts": true,
                "hasActiveLiveAccounts": false
            }))
    } else {
        ResponseTemplate::new(status).set_body_json(serde_json::json!({
            "errorCode": "error.switch.accountId-must-be-different"
        }))
    };
    Mock::given(method("PUT"))
        .and(path("/session"))
        .respond_with(template)
        .mount(server)
        .await;
}

/// The security tokens each `/data` request carried, in order.
async fn security_tokens(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/data")
        .map(|r| {
            r.headers
                .get("X-SECURITY-TOKEN")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// A real v2 session — CST / X-SECURITY-TOKEN, with the configured account
/// selected through `PUT /session` — recovers when IG invalidates it.
///
/// The replay must go out on the same key and with the *re-issued* tokens.
#[tokio::test]
async fn test_v2_invalidated_session_replays_on_same_key_with_new_tokens() {
    let server = MockServer::start().await;
    mount_v2_login(&server, "BS0Y3").await;
    mount_v2_switch(&server, 200).await;

    // First data call is rejected; the replay after re-authentication succeeds.
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.client-token-invalid"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_data_ok(&server).await;

    let client =
        HttpClient::new_lazy(v2_config(&server.uri(), "key-a", "BSI1I")).expect("client builds");

    client
        .get::<Dummy>("/data", Some(1))
        .await
        .expect("recovered after re-authenticating");

    let keys = keys_used(&server).await;
    assert_eq!(keys.len(), 2, "the rejected call plus one replay");
    assert_eq!(keys[0], keys[1], "the replay stayed on the same key");

    let tokens = security_tokens(&server).await;
    assert_eq!(
        tokens[1], "xst-after-switch",
        "the replay used the token re-issued by the switch, got {tokens:?}"
    );

    let switches = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/session" && r.method == wiremock::http::Method::PUT)
        .count();
    assert!(
        switches >= 2,
        "the configured account was selected again after the re-login"
    );
}

/// With two v2 keys and both sessions dead, the replay must not wander onto the
/// other key: that key was not re-authenticated, so it would burn the single
/// replay on a session that is equally invalid.
#[tokio::test]
async fn test_v2_replay_does_not_move_to_another_key() {
    let server = MockServer::start().await;
    mount_v2_login(&server, "BS0Y3").await;
    mount_v2_switch(&server, 200).await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.client-token-invalid"
        })))
        .mount(&server)
        .await;

    // Two keys, so a pool switch is refused - but this client never switches:
    // the account equals the login default, so no PUT is needed.
    let mut config = v2_config(&server.uri(), "key-a,key-b", "BS0Y3");
    config.credentials.account_id = "BS0Y3".to_string();
    let client = HttpClient::new_lazy(config).expect("client builds");

    let err = client
        .get::<Dummy>("/data", Some(1))
        .await
        .expect_err("every attempt is rejected");
    assert!(matches!(err, AppError::Unauthorized), "got {err:?}");

    let keys = keys_used(&server).await;
    assert_eq!(keys.len(), 2, "one attempt and one replay, got {keys:?}");
    assert_eq!(
        keys[0], keys[1],
        "the replay stayed on the re-authenticated key, got {keys:?}"
    );
}

/// A failed `PUT /session` must not leave the login's default account cached.
///
/// Otherwise the next request runs silently against the wrong account, or spins
/// on 401 — the session and the selected account have to move together.
#[tokio::test]
async fn test_v2_failed_switch_leaves_no_usable_session() {
    let server = MockServer::start().await;
    mount_v2_login(&server, "BS0Y3").await;
    mount_v2_switch(&server, 403).await;
    mount_data_ok(&server).await;

    let client =
        HttpClient::new_lazy(v2_config(&server.uri(), "key-a", "BSI1I")).expect("client builds");

    let err = client
        .get::<Dummy>("/data", Some(1))
        .await
        .expect_err("the account could not be selected");
    assert!(
        !matches!(err, AppError::Unauthorized),
        "surfaced as {err:?}"
    );

    // Nothing may have gone out against the login's default account.
    let data = keys_used(&server).await;
    assert!(
        data.is_empty(),
        "no request ran against the wrong account, got {data:?}"
    );
}

/// `default_account = true` is refused rather than silently ignored: making an
/// account the login default is not something this client does.
#[tokio::test]
async fn test_switch_account_rejects_default_account_true() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a", 20, 1, 20))
        .expect("client builds");

    let err = client
        .switch_account("BSI1I", Some(true))
        .await
        .expect_err("the flag is not silently dropped");
    assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
}

/// On v3 the selected account survives a re-login.
///
/// The session is rebuilt from IG's response, which reports the login's default
/// account, so an account kept inside the session would be silently undone by
/// any refresh or 401 recovery.
#[tokio::test]
async fn test_v3_selected_account_survives_reauthentication() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;

    // One rejection forces a re-login mid-flight.
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.client-token-invalid"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 1, 20))
        .expect("client builds");

    client
        .switch_account("BSI1I", None)
        .await
        .expect("v3 switching is free");

    // This request is rejected once, re-authenticates, and replays.
    client
        .get::<Dummy>("/data", Some(1))
        .await
        .expect("recovered");

    let accounts: std::collections::HashSet<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/data")
        .filter_map(|r| {
            r.headers
                .get("IG-ACCOUNT-ID")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        })
        .collect();

    assert_eq!(
        accounts,
        std::iter::once("BSI1I".to_string()).collect(),
        "every request kept the selected account across the re-login, got {accounts:?}"
    );
}

/// Switching accounts also switches the account-wide budget: the new account
/// must not inherit what the previous one had already spent.
#[tokio::test]
async fn test_switching_accounts_switches_the_account_budget() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let mut config = pool_config_burst(&server.uri(), "key-a", 100, 60, 100);
    config.credentials.account_id = "BUDGET-A".to_string();
    let client = HttpClient::new_lazy(config).expect("client builds");

    // Drain a few tokens from account A's bucket.
    for _ in 0..3 {
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            client.get::<Dummy>("/data", Some(1)),
        )
        .await;
    }

    client
        .switch_account("BUDGET-B", None)
        .await
        .expect("switch succeeds");

    // A fresh account starts with a full bucket, so this goes out promptly
    // rather than waiting on the previous account's spent allowance.
    let started = Instant::now();
    let served = tokio::time::timeout(
        Duration::from_secs(3),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await;
    assert!(
        served.is_ok(),
        "the new account had its own budget, waited {:?}",
        started.elapsed()
    );
}

/// `Client` exposes the account switch, so a service holding one client per IG
/// login can reach that login's other accounts without reaching for internals.
#[tokio::test]
async fn test_client_exposes_switch_account() {
    let server = MockServer::start().await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client = ig_client::application::client::Client::with_config(pool_config_burst(
        &server.uri(),
        "key-a",
        20,
        1,
        20,
    ))
    .expect("client builds");

    let before = server.received_requests().await.unwrap_or_default().len();
    client
        .switch_account("BSI1I", None)
        .await
        .expect("v3 switching is supported through Client");
    let after = server.received_requests().await.unwrap_or_default().len();

    assert_eq!(after, before, "the switch cost no HTTP request");
}

/// Mounts a `/session` that refuses one key outright, the way IG answers a
/// disabled key: a 403 whose code is not an allowance one.
async fn mount_login_refused_for(server: &MockServer, key: &str) {
    Mock::given(method("POST"))
        .and(path("/session"))
        .and(wiremock::matchers::header("X-IG-API-KEY", key))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.security.api-key-disabled"
        })))
        .with_priority(1)
        .mount(server)
        .await;
}

/// How many `/session` requests carried `key`.
async fn logins_with(server: &MockServer, key: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| {
            r.url.path() == "/session"
                && r.headers.get("X-IG-API-KEY").and_then(|v| v.to_str().ok()) == Some(key)
        })
        .count()
}

/// A key IG refuses at login is parked: the request is served by another key,
/// and later requests do not try that key's login again (production pattern: a
/// pool with one disabled key failed a request every time it reached it).
#[tokio::test]
async fn test_pool_refused_key_is_parked_and_requests_succeed_on_another() {
    let server = MockServer::start().await;
    mount_login_refused_for(&server, "key-a").await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 60, 20))
        .expect("client builds");

    for request in 0..6 {
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            client.get::<Dummy>("/data", Some(1)),
        )
        .await;
        assert!(
            matches!(result, Ok(Ok(_))),
            "request {request} succeeded on the other key, got {result:?}"
        );
    }

    assert_eq!(
        logins_with(&server, "key-a").await,
        1,
        "the refused key logged in once"
    );
    assert!(
        keys_used(&server).await.iter().all(|k| k == "key-b"),
        "every data request went out on the key that works"
    );
}

/// Eager construction skips a refused key too.
#[tokio::test]
async fn test_new_skips_a_refused_key() {
    let server = MockServer::start().await;
    mount_login_refused_for(&server, "key-a").await;
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client = tokio::time::timeout(
        Duration::from_secs(8),
        HttpClient::new(pool_config_burst(&server.uri(), "key-a,key-b", 20, 60, 20)),
    )
    .await;

    assert!(matches!(client, Ok(Ok(_))), "built on the second key");
}

/// When every key is refused the request fails at once, as before, instead of
/// waiting out an hour-long cooldown inside the request.
#[tokio::test]
async fn test_pool_every_key_refused_fails_fast() {
    let server = MockServer::start().await;
    mount_login_refused_for(&server, "key-a").await;
    mount_login_refused_for(&server, "key-b").await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 60, 20))
        .expect("client builds");

    for _ in 0..2 {
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            client.get::<Dummy>("/data", Some(1)),
        )
        .await;
        assert!(
            matches!(result, Ok(Err(_))),
            "the request fails rather than hangs, got {result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(8));
    }
    assert!(
        keys_used(&server).await.is_empty(),
        "no data request went out"
    );
}

/// The last usable key is never parked. If IG refuses every key for a while
/// (not a bad key: an IG-wide 403, say), the pool must recover as soon as IG
/// does, not stay shut for the hour a parked key waits out.
#[tokio::test]
async fn test_pool_last_usable_key_is_not_parked_and_recovers() {
    let server = MockServer::start().await;
    for key in ["key-a", "key-b"] {
        Mock::given(method("POST"))
            .and(path("/session"))
            .and(wiremock::matchers::header("X-IG-API-KEY", key))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "errorCode": "error.public-api.failure.unavailable"
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
    }
    mount_login_ok(&server).await;
    mount_data_ok(&server).await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 60, 20))
        .expect("client builds");

    let first = tokio::time::timeout(
        Duration::from_secs(8),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await;
    assert!(
        matches!(first, Ok(Err(_))),
        "both keys refused: the request fails, got {first:?}"
    );

    let second = tokio::time::timeout(
        Duration::from_secs(8),
        client.get::<Dummy>("/data", Some(1)),
    )
    .await;
    assert!(
        matches!(second, Ok(Ok(_))),
        "IG answers again and the unparked key serves, got {second:?}"
    );
}

/// Trading follows a refused primary off its key: the order is sent on a key
/// that logs in, which becomes the primary, so the next order uses it too.
#[tokio::test]
async fn test_pool_trading_moves_off_a_refused_primary() {
    let server = MockServer::start().await;
    mount_login_refused_for(&server, "key-a").await;
    mount_login_ok(&server).await;
    Mock::given(method("POST"))
        .and(path("/positions/otc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    let client = HttpClient::new_lazy(pool_config_burst(&server.uri(), "key-a,key-b", 20, 60, 20))
        .expect("client builds");

    for _ in 0..2 {
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            client.post::<_, Dummy>("/positions/otc", serde_json::json!({}), Some(2)),
        )
        .await;
        assert!(
            matches!(result, Ok(Ok(_))),
            "order accepted, got {result:?}"
        );
    }

    let orders: Vec<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/positions/otc")
        .map(|r| {
            r.headers
                .get("X-IG-API-KEY")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(
        orders,
        ["key-b", "key-b"],
        "both orders on the key that logs in"
    );
    assert_eq!(
        logins_with(&server, "key-a").await,
        1,
        "the refused primary tried once"
    );
}

/// Regression for #127: v2 login must serialize per key, never publish the
/// default login account before `PUT /session` completes (even if a concurrent
/// waiter is cancelled mid-switch), and preserve the switched account B across
/// a subsequent 401 re-authentication on `GET /positions` v2.
#[tokio::test]
async fn test_v2_auth_serializes_switch_and_preserves_switched_account_on_401() {
    let server = MockServer::start().await;
    use std::sync::Arc;
    use wiremock::matchers::header;
    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("CST", "CST-DEF")
                .insert_header("X-SECURITY-TOKEN", "XST-DEF")
                .set_body_json(serde_json::json!({
                    "accountType": "CFD",
                    "accountInfo": {
                        "balance": 0.0,
                        "deposit": 0.0,
                        "profitLoss": 0.0,
                        "available": 0.0
                    },
                    "currencyIsoCode": "EUR",
                    "currencySymbol": "€",
                    "currentAccountId": "DEFAULT_ACC",
                    "lightstreamerEndpoint": "https://example.invalid",
                    "accounts": [
                        {"accountId": "DEFAULT_ACC", "accountName": "Default", "preferred": true, "accountType": "CFD"},
                        {"accountId": "ACC-A", "accountName": "A", "preferred": false, "accountType": "CFD"},
                        {"accountId": "ACC-B", "accountName": "B", "preferred": false, "accountType": "CFD"}
                    ],
                    "clientId": "CLIENT",
                    "timezoneOffset": 0,
                    "hasActiveDemoAccounts": true,
                    "hasActiveLiveAccounts": false,
                    "trailingStopsEnabled": false,
                    "reroutingEnvironment": null,
                    "dealingEnabled": true
                })),
        )
        .mount(&server)
        .await;

    struct NotifyingDelayedSwitch {
        entered: Arc<tokio::sync::Notify>,
        delay: Duration,
    }
    impl wiremock::Respond for NotifyingDelayedSwitch {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            self.entered.notify_one();
            ResponseTemplate::new(200)
                .set_delay(self.delay)
                .insert_header("CST", "CST-A")
                .insert_header("X-SECURITY-TOKEN", "XST-A")
                .set_body_json(serde_json::json!({"trailingStopsEnabled": false}))
        }
    }

    // Deterministically signal when `PUT /session` for ACC-A is entered so we
    // can test both surviving concurrent waiters and cancelling the login owner.
    let put_entered = Arc::new(tokio::sync::Notify::new());
    Mock::given(method("PUT"))
        .and(path("/session"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"accountId": "ACC-A"}),
        ))
        .respond_with(NotifyingDelayedSwitch {
            entered: Arc::clone(&put_entered),
            delay: Duration::from_millis(120),
        })
        .mount(&server)
        .await;

    // `PUT /session` for ACC-B returns `XST-B`.
    Mock::given(method("PUT"))
        .and(path("/session"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"accountId": "ACC-B"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("CST", "CST-B")
                .insert_header("X-SECURITY-TOKEN", "XST-B")
                .set_body_json(serde_json::json!({"trailingStopsEnabled": false})),
        )
        .mount(&server)
        .await;

    // First `GET /positions` with XST-B returns 401; replay after re-auth must
    // still carry XST-B (NOT XST-DEF or XST-A) and succeed.
    Mock::given(method("GET"))
        .and(path("/positions"))
        .and(header("X-SECURITY-TOKEN", "XST-B"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.client-token-invalid"
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/positions"))
        .and(header("X-SECURITY-TOKEN", "XST-B"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .with_priority(2)
        .mount(&server)
        .await;

    let mut cfg = pool_config_burst(&server.uri(), "key-v2", 50, 1, 50);
    cfg.api_version = Some(2);
    cfg.credentials.account_id = "ACC-A".to_string();
    let client = Arc::new(HttpClient::new_lazy(cfg).expect("client builds"));

    // Case 1: Surviving concurrent callers both wait for `PUT /session` to
    // complete and both observe ACC-A / XST-A (never DEFAULT_ACC).
    let c1 = Arc::clone(&client);
    let c2 = Arc::clone(&client);
    let notified = put_entered.notified();
    let h1 = tokio::spawn(async move { c1.get_session().await });
    notified.await;
    let h2 = tokio::spawn(async move { c2.get_session().await });
    let sess1 = h1
        .await
        .expect("task 1 joined")
        .expect("caller 1 selected ACC-A");
    let sess2 = h2
        .await
        .expect("task 2 joined")
        .expect("caller 2 waited for ACC-A");
    assert_eq!(sess1.account_id, "ACC-A");
    assert_eq!(sess1.x_security_token.as_deref(), Some("XST-A"));
    assert_eq!(sess2.account_id, "ACC-A");
    assert_eq!(sess2.x_security_token.as_deref(), Some("XST-A"));

    // Case 2: Cancel the actual login owner while `PUT /session` is in flight;
    // the next caller must authenticate safely to ACC-A and never observe
    // DEFAULT_ACC.
    let mut cfg_cancel = pool_config_burst(&server.uri(), "key-v2-cancel", 50, 1, 50);
    cfg_cancel.api_version = Some(2);
    cfg_cancel.credentials.account_id = "ACC-A".to_string();
    let cancel_client = Arc::new(HttpClient::new_lazy(cfg_cancel).expect("client builds"));
    let owner_notified = put_entered.notified();
    let owner_client = Arc::clone(&cancel_client);
    let owner = tokio::spawn(async move { owner_client.get_session().await });
    owner_notified.await;
    owner.abort();
    let owner_res = owner.await;
    assert!(
        owner_res.is_err() && owner_res.unwrap_err().is_cancelled(),
        "login owner must be cancelled mid-switch"
    );
    let recovery_sess = cancel_client
        .get_session()
        .await
        .expect("next caller after cancelled login owner must authenticate cleanly");
    assert_eq!(recovery_sess.account_id, "ACC-A");
    assert_eq!(recovery_sess.x_security_token.as_deref(), Some("XST-A"));

    // Switch A -> B, then trigger 401 on GET /positions v2.
    client
        .switch_account("ACC-B", None)
        .await
        .expect("switch to ACC-B succeeds");
    let res = client.get::<Dummy>("/positions", Some(2)).await;
    assert!(
        res.is_ok(),
        "GET /positions should replay once for ACC-B after 401, got {res:?}"
    );

    // Every `/positions` request must have used XST-B, never XST-DEF or XST-A.
    let position_tokens: Vec<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/positions")
        .map(|r| {
            r.headers
                .get("X-SECURITY-TOKEN")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(position_tokens, vec!["XST-B", "XST-B"]);
}

/// Regression for #128: switching accounts on OAuth (v3) must update both
/// `GET /session?fetchSessionTokens=true` (`IG-ACCOUNT-ID`) and the returned
/// `WebsocketInfo.account_id`, both before and after a session refresh.
#[tokio::test]
async fn test_oauth_switch_account_uses_selected_account_for_ws_info_before_and_after_refresh() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "clientId": "CLIENT",
            "accountId": "ACC-A",
            "timezoneOffset": 0,
            "lightstreamerEndpoint": "https://ls.example.invalid",
            "oauthToken": {
                "access_token": "ACCESS-TOK",
                "refresh_token": "REFRESH-TOK",
                "scope": "profile",
                "token_type": "Bearer",
                "expires_in": "3600"
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/session"))
        .and(wiremock::matchers::query_param(
            "fetchSessionTokens",
            "true",
        ))
        .and(header("IG-ACCOUNT-ID", "ACC-B"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("CST", "CST-B")
                .insert_header("X-SECURITY-TOKEN", "XST-B")
                .set_body_json(serde_json::json!({})),
        )
        .expect(2)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/data"))
        .and(header("IG-ACCOUNT-ID", "ACC-B"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.oauth-token-invalid"
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .and(header("IG-ACCOUNT-ID", "ACC-B"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .with_priority(2)
        .mount(&server)
        .await;

    let mut cfg = pool_config_burst(&server.uri(), "key-v3", 50, 1, 50);
    cfg.api_version = Some(3);
    cfg.credentials.account_id = "ACC-A".to_string();
    let client = HttpClient::new_lazy(cfg).expect("client builds");

    // Warm ACC-A first so the cached session initially belongs to ACC-A.
    let initial = client.get_session().await.expect("initial login for ACC-A");
    assert_eq!(initial.account_id, "ACC-A");

    client
        .switch_account("ACC-B", None)
        .await
        .expect("OAuth switch succeeds");

    // Before refresh: ws_info must fetch tokens with IG-ACCOUNT-ID=ACC-B and
    // report ACC-B (so PRICE:{account_id}:{epic} uses ACC-B).
    let ws1 = client.ws_info().await.expect("ws_info before refresh");
    assert_eq!(ws1.account_id, "ACC-B");
    assert_eq!(ws1.cst.as_deref(), Some("CST-B"));
    assert_eq!(ws1.x_security_token.as_deref(), Some("XST-B"));
    assert_eq!(
        format!("PRICE:{}:IX.D.FTSE.DAILY.IP", ws1.account_id),
        "PRICE:ACC-B:IX.D.FTSE.DAILY.IP"
    );

    // Trigger an OAuth refresh via 401 on REST call (must stay on ACC-B).
    let res = client.get::<Dummy>("/data", Some(1)).await;
    assert!(res.is_ok(), "REST call after refresh uses ACC-B: {res:?}");

    // After refresh: ws_info must STILL use ACC-B for both the token request
    // and the PRICE subscription identity.
    let ws2 = client.ws_info().await.expect("ws_info after refresh");
    assert_eq!(ws2.account_id, "ACC-B");
    assert_eq!(ws2.cst.as_deref(), Some("CST-B"));
    assert_eq!(ws2.x_security_token.as_deref(), Some("XST-B"));
    assert_eq!(
        format!("PRICE:{}:IX.D.FTSE.DAILY.IP", ws2.account_id),
        "PRICE:ACC-B:IX.D.FTSE.DAILY.IP"
    );
}

/// Regression for #140: `HttpClient::logout()` must revoke every warmed API key
/// slot without logging into cold slots, always clear local sessions, and
/// surface a partial revocation failure.
#[tokio::test]
async fn test_pool_logout_revokes_all_warmed_slots_and_leaves_cold_keys_cold() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;
    mount_login_ok(&server).await;

    // First call on key-a hits API key allowance so the pool rotates and warms
    // key-b; key-c remains cold.
    Mock::given(method("GET"))
        .and(path("/data"))
        .and(header("X-IG-API-KEY", "key-a"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "errorCode": "error.public-api.exceeded-api-key-allowance"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .and(header("X-IG-API-KEY", "key-b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    // Logout: fail the FIRST warmed slot (key-a) with 400 (non-retryable) so we
    // prove logout continues to revoke key-b and clears BOTH local caches;
    // key-c must never be called.
    Mock::given(method("DELETE"))
        .and(path("/session"))
        .and(header("X-IG-API-KEY", "key-a"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "errorCode": "error.logout.failed"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/session"))
        .and(header("X-IG-API-KEY", "key-b"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/session"))
        .and(header("X-IG-API-KEY", "key-c"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let cfg = pool_config_burst(&server.uri(), "key-a,key-b,key-c", 50, 1, 50);
    let client = HttpClient::new_lazy(cfg).expect("client builds");

    // Warm key-a and key-b; key-c stays cold.
    let res = client.get::<Dummy>("/data", Some(1)).await;
    assert!(res.is_ok(), "rotated to key-b: {res:?}");
    assert_eq!(logins_with(&server, "key-a").await, 1);
    assert_eq!(logins_with(&server, "key-b").await, 1);
    assert_eq!(logins_with(&server, "key-c").await, 0);

    // Logout reports key-a's failure, still revokes key-b, clears both local
    // sessions, and never logs into key-c.
    let logout_res = client.logout().await;
    assert!(
        logout_res.is_err(),
        "partial revocation failure on first warmed slot must be reported"
    );
    assert!(
        !client.auth().has_ready_session().await,
        "local session must be cleared even when revocation fails"
    );
    // Calling logout a second time must succeed with zero additional DELETE
    // requests (verifying both key-a and key-b caches were cleared).
    let second_logout = client.logout().await;
    assert!(
        second_logout.is_ok(),
        "second logout must succeed with no cached sessions left: {second_logout:?}"
    );
    assert_eq!(
        logins_with(&server, "key-c").await,
        0,
        "cold key must stay cold during logout"
    );
}

/// Regression for #127: an incomplete v2 account switch (missing
/// `X-SECURITY-TOKEN` header) after a 401 must fail and prevent replaying the
/// request with the previous account's token.
#[tokio::test]
async fn test_v2_incomplete_switch_without_xst_after_401_prevents_replay() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("CST", "CST-DEF")
                .insert_header("X-SECURITY-TOKEN", "XST-DEF")
                .set_body_json(serde_json::json!({
                    "accountType": "CFD",
                    "accountInfo": {
                        "balance": 0.0,
                        "deposit": 0.0,
                        "profitLoss": 0.0,
                        "available": 0.0
                    },
                    "currencyIsoCode": "EUR",
                    "currencySymbol": "€",
                    "currentAccountId": "ACC-A",
                    "lightstreamerEndpoint": "https://ls.example.invalid",
                    "accounts": [
                        {"accountId": "ACC-A", "accountName": "A", "preferred": true, "accountType": "CFD"},
                        {"accountId": "ACC-B", "accountName": "B", "preferred": false, "accountType": "CFD"}
                    ],
                    "clientId": "CLIENT",
                    "timezoneOffset": 0,
                    "hasActiveDemoAccounts": true,
                    "hasActiveLiveAccounts": false,
                    "trailingStopsEnabled": false,
                    "reroutingEnvironment": null,
                    "dealingEnabled": true
                })),
        )
        .mount(&server)
        .await;

    // First switch A -> B succeeds with XST-B; second switch (during 401
    // re-auth) omits X-SECURITY-TOKEN.
    Mock::given(method("PUT"))
        .and(path("/session"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"accountId": "ACC-B"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("CST", "CST-B")
                .insert_header("X-SECURITY-TOKEN", "XST-B")
                .set_body_json(serde_json::json!({"trailingStopsEnabled": false})),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"accountId": "ACC-B"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("CST", "CST-B2")
                .set_body_json(serde_json::json!({"trailingStopsEnabled": false})),
        )
        .with_priority(2)
        .mount(&server)
        .await;

    // `/positions` returns 401 once and must NEVER be replayed after the
    // incomplete switch.
    Mock::given(method("GET"))
        .and(path("/positions"))
        .and(header("X-SECURITY-TOKEN", "XST-B"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.client-token-invalid"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut cfg = pool_config_burst(&server.uri(), "key-v2-incomplete", 50, 1, 50);
    cfg.api_version = Some(2);
    cfg.credentials.account_id = "ACC-A".to_string();
    let client = HttpClient::new_lazy(cfg).expect("client builds");

    client
        .switch_account("ACC-B", None)
        .await
        .expect("initial switch to ACC-B succeeds");

    let err = client
        .get::<Dummy>("/positions", Some(2))
        .await
        .expect_err("incomplete switch without X-SECURITY-TOKEN must fail instead of replaying");
    assert!(
        matches!(
            err,
            AppError::Auth(ig_client::error::AuthError::MissingSessionToken(_))
        ),
        "expected MissingSessionToken error, got {err:?}"
    );
}

/// Regression for #127: concurrent 401 responses for the same invalidated
/// session must collapse into a single re-authentication request.
#[tokio::test]
async fn test_concurrent_401_forced_refreshes_collapse_into_single_login() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::header;

    let server = MockServer::start().await;
    let login_count = Arc::new(AtomicUsize::new(0));

    struct CountingLogin {
        count: Arc<AtomicUsize>,
    }
    impl wiremock::Respond for CountingLogin {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(40))
                .insert_header("CST", format!("CST-{n}"))
                .insert_header("X-SECURITY-TOKEN", format!("XST-{n}"))
                .set_body_json(serde_json::json!({
                    "accountType": "CFD",
                    "accountInfo": {
                        "balance": 0.0,
                        "deposit": 0.0,
                        "profitLoss": 0.0,
                        "available": 0.0
                    },
                    "currencyIsoCode": "EUR",
                    "currencySymbol": "€",
                    "currentAccountId": "ACC-A",
                    "lightstreamerEndpoint": "https://ls.example.invalid",
                    "accounts": [
                        {"accountId": "ACC-A", "accountName": "A", "preferred": true, "accountType": "CFD"}
                    ],
                    "clientId": "CLIENT",
                    "timezoneOffset": 0,
                    "hasActiveDemoAccounts": true,
                    "hasActiveLiveAccounts": false,
                    "trailingStopsEnabled": false,
                    "reroutingEnvironment": null,
                    "dealingEnabled": true
                }))
        }
    }

    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(CountingLogin {
            count: Arc::clone(&login_count),
        })
        .mount(&server)
        .await;

    // First token (XST-1) always returns 401; refreshed token (XST-2) succeeds.
    Mock::given(method("GET"))
        .and(path("/positions"))
        .and(header("X-SECURITY-TOKEN", "XST-1"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "errorCode": "error.security.client-token-invalid"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/positions"))
        .and(header("X-SECURITY-TOKEN", "XST-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    let mut cfg = pool_config_burst(&server.uri(), "key-v2-collapse", 50, 1, 50);
    cfg.api_version = Some(2);
    cfg.credentials.account_id = "ACC-A".to_string();
    let client = Arc::new(HttpClient::new_lazy(cfg).expect("client builds"));

    // Warm the initial session (login #1 -> XST-1).
    let sess = client.get_session().await.expect("initial login");
    assert_eq!(sess.x_security_token.as_deref(), Some("XST-1"));
    assert_eq!(login_count.load(Ordering::SeqCst), 1);

    // Fire 6 concurrent requests that all hit 401 with XST-1; all must succeed
    // and trigger exactly ONE additional login (total = 2).
    let mut handles = Vec::new();
    for _ in 0..6 {
        let c = Arc::clone(&client);
        handles.push(tokio::spawn(async move {
            c.get::<Dummy>("/positions", Some(2)).await
        }));
    }
    for h in handles {
        let res = h.await.expect("task joined");
        assert!(res.is_ok(), "replayed request should succeed: {res:?}");
    }
    assert_eq!(
        login_count.load(Ordering::SeqCst),
        2,
        "concurrent 401s on the same session must collapse into a single forced refresh"
    );
}

/// Regression for #127: simultaneous 401 responses followed by a failed login
/// must share the single failed login (preserving the typed error variant)
/// across all queued callers, while allowing a later independent call to retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_401_failed_login_shares_failure_and_allows_later_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use wiremock::matchers::header;

    const UNIQUE_ACC: &str = "ACC-FAIL-SHARE-127";

    let server = MockServer::start().await;
    let login_count = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new((Mutex::new(0usize), Condvar::new()));

    struct Counting401 {
        gate: Arc<(Mutex<usize>, Condvar)>,
    }
    impl wiremock::Respond for Counting401 {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            let (lock, cvar) = &*self.gate;
            let mut count = lock.lock().expect("gate lock");
            *count += 1;
            cvar.notify_all();
            ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "errorCode": "error.security.client-token-invalid"
            }))
        }
    }

    struct FlakyLogin {
        count: Arc<AtomicUsize>,
        gate: Arc<(Mutex<usize>, Condvar)>,
    }
    impl wiremock::Respond for FlakyLogin {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 2 {
                // Wait deterministically until all 5 401 responses have been
                // served so every waiter joins this single failed login.
                let (lock, cvar) = &*self.gate;
                let guard = lock.lock().expect("gate lock");
                let _ = cvar.wait_timeout_while(guard, Duration::from_secs(2), |c| *c < 5);
                return ResponseTemplate::new(401)
                    .set_delay(Duration::from_millis(50))
                    .set_body_json(serde_json::json!({
                        "errorCode": "error.security.invalid-details"
                    }));
            }
            ResponseTemplate::new(200)
                .insert_header("CST", format!("CST-{n}"))
                .insert_header("X-SECURITY-TOKEN", format!("XST-{n}"))
                .set_body_json(serde_json::json!({
                    "accountType": "CFD",
                    "accountInfo": {
                        "balance": 0.0,
                        "deposit": 0.0,
                        "profitLoss": 0.0,
                        "available": 0.0
                    },
                    "currencyIsoCode": "EUR",
                    "currencySymbol": "€",
                    "currentAccountId": UNIQUE_ACC,
                    "lightstreamerEndpoint": "https://ls.example.invalid",
                    "accounts": [
                        {"accountId": UNIQUE_ACC, "accountName": "FailShare", "preferred": true, "accountType": "CFD"}
                    ],
                    "clientId": "CLIENT",
                    "timezoneOffset": 0,
                    "hasActiveDemoAccounts": true,
                    "hasActiveLiveAccounts": false,
                    "trailingStopsEnabled": false,
                    "reroutingEnvironment": null,
                    "dealingEnabled": true
                }))
        }
    }

    Mock::given(method("POST"))
        .and(path("/session"))
        .respond_with(FlakyLogin {
            count: Arc::clone(&login_count),
            gate: Arc::clone(&gate),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/positions"))
        .and(header("X-SECURITY-TOKEN", "XST-1"))
        .respond_with(Counting401 {
            gate: Arc::clone(&gate),
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/positions"))
        .and(header("X-SECURITY-TOKEN", "XST-3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    let mut cfg = pool_config_burst(&server.uri(), "key-v2-fail-share", 50, 1, 50);
    cfg.api_version = Some(2);
    cfg.credentials.account_id = UNIQUE_ACC.to_string();
    let client = Arc::new(HttpClient::new_lazy(cfg).expect("client builds"));

    // Login #1 succeeds with XST-1.
    let sess = client.get_session().await.expect("initial login");
    assert_eq!(sess.x_security_token.as_deref(), Some("XST-1"));
    assert_eq!(login_count.load(Ordering::SeqCst), 1);

    // 5 concurrent 401s hit login #2 (which returns 401 -> AppError::Unauthorized).
    // All 5 must receive the exact `AppError::Unauthorized` variant and share
    // that single failed login (total logins == 2, not 6).
    let mut handles = Vec::new();
    for _ in 0..5 {
        let c = Arc::clone(&client);
        handles.push(tokio::spawn(async move {
            c.get::<Dummy>("/positions", Some(2)).await
        }));
    }
    for h in handles {
        let res = h.await.expect("task joined");
        assert!(
            matches!(res, Err(AppError::Unauthorized)),
            "all concurrent waiters must observe the exact AppError::Unauthorized variant, got {res:?}"
        );
    }
    assert_eq!(
        login_count.load(Ordering::SeqCst),
        2,
        "queued callers must share the failed login rather than issuing repeated logins"
    );

    // A later independent request must be allowed to retry cleanly (login #3 -> XST-3).
    let later = client.get::<Dummy>("/positions", Some(2)).await;
    assert!(
        later.is_ok(),
        "later independent retry must succeed after previous in-flight failure cleared: {later:?}"
    );
    assert_eq!(login_count.load(Ordering::SeqCst), 3);
}
