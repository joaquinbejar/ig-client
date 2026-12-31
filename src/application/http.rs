/******************************************************************************
   Author: Joaquín Béjar García
   Email: jb@taunais.com
   Date: 20/10/25
******************************************************************************/

//! HTTP client and request execution for the IG Markets API.
//!
//! This module owns all outbound HTTP I/O: the shared `reqwest` client, rate
//! limiting, finite retry with backoff, and the automatic token
//! refresh-and-replay contract. It lives in the `application` layer because it
//! depends on `Auth`, `Session`, `Config` and `RateLimiter` — the pure `model`
//! layer must not perform I/O.

use crate::application::auth::{Auth, Session, WebsocketInfo};
use crate::application::config::{Config, RateLimiterConfig};
use crate::application::rate_limiter::{RateLimitClass, RateLimiter};
use crate::constants::USER_AGENT;
use crate::error::AppError;
use crate::model::retry::{RequestPolicy, RetryConfig};
use reqwest::Client as HttpInternalClient;
use reqwest::{Client, Method, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, error, warn};

/// Simplified client for IG Markets API with automatic authentication
///
/// This client handles all authentication complexity internally, including:
/// - Initial login
/// - OAuth token refresh
/// - Re-authentication when tokens expire
/// - Account switching
/// - Rate limiting for all API requests
pub struct HttpClient {
    auth: Arc<Auth>,
    http_client: HttpInternalClient,
    /// Persistent transport for requests that must never be replayed. Reqwest
    /// configures retries and redirects per client, not per request.
    single_attempt_client: HttpInternalClient,
    config: Arc<Config>,
    /// One entry per API key in the pool. `pool[0]` owns the same [`Auth`] and
    /// [`RateLimiter`] as the fields above, so a single-key configuration keeps
    /// the historical behaviour exactly.
    pool: Vec<KeySlot>,
    /// The account every request is issued against, with the budget that
    /// belongs to it.
    ///
    /// Kept outside the sessions on purpose. On v3 the account is not a property
    /// of the session at all — an OAuth token identifies the client and the
    /// account travels in `IG-ACCOUNT-ID` per request — so storing it per
    /// session would scatter one value across N keys and lose it on every
    /// re-login. One shared value also makes a switch atomic: a request either
    /// sees the old account or the new one, never a half-switched pool.
    selected: Arc<StdMutex<SelectedAccount>>,
    /// The slot whose session this client exposes, and the one trading is
    /// pinned to.
    ///
    /// Starts at 0 and moves whenever that key turns out to be unusable — at
    /// construction, or later, on the lazy path where the first login only
    /// happens when a request arrives. Pointing `auth`, `ws_info` and order
    /// traffic at a key that cannot log in would break exactly the paths that
    /// have no second key to fall back on.
    primary: AtomicUsize,
    /// Round-robin starting point for slot selection.
    ///
    /// Without it every caller scans the pool from index 0, so concurrent
    /// requests pile onto the first key while the rest sit idle. Advancing it
    /// per selection spreads equally-available keys evenly.
    cursor: AtomicUsize,
    /// Serialises "may this key be parked? then park it". Two requests refused
    /// at the same moment on different keys could otherwise each see the other
    /// key still usable and park both, shutting the pool for an hour. Held only
    /// for that check and the store, never across an await.
    park_lock: StdMutex<()>,
    /// Serializes client-level account switches (`switch_account`) so concurrent
    /// v2 or v3 switches cannot interleave their `Auth` session update with the
    /// client's `selected` account / per-slot effective account updates.
    switch_lock: AsyncMutex<()>,
}

/// The account in force and the account-wide budget metered against it.
///
/// They travel together because they change together: pointing the client at a
/// different account must also point it at that account's bucket, or the new
/// account would be paced against the previous one's remaining allowance.
struct SelectedAccount {
    id: String,
    limiter: RateLimiter,
}

/// One API key of the pool, with the session and pacing budget that belong to it.
///
/// IG meters its non-trading allowance **per API key**, so each key needs both
/// its own session (`CST` / `X-SECURITY-TOKEN` are issued per key) and its own
/// rate limiter. Sharing either across keys would defeat the point: a single
/// bucket would pace the whole pool at one key's rate.
struct KeySlot {
    api_key: String,
    auth: Arc<Auth>,
    rate_limiter: RateLimiter,
    /// Set when IG rejects this key with an allowance error; the slot is skipped
    /// until the instant passes, so the pool stops handing work to a key that
    /// has already told us it is empty.
    cooldown_until: Arc<StdMutex<Option<Instant>>>,
}

/// How long a key is skipped after IG rejects it for exceeding its allowance.
///
/// The observed bucket refills at roughly its sustained rate, so a minute is
/// enough for a saturated key to become useful again without parking it for so
/// long that the pool shrinks under sustained load.
const KEY_COOLDOWN: Duration = Duration::from_secs(60);

/// How long a key is skipped after IG refuses its login outright.
///
/// A 403 at login that is not an allowance code (a disabled or revoked key, a
/// key not valid for this environment) does not recover by itself within
/// minutes. Without this, every request that reached that key's slot logged in
/// again and failed, while the pool's other keys could have served it.
const KEY_REFUSED_COOLDOWN: Duration = Duration::from_secs(3600);

/// Whether a login failure is IG refusing this key, as opposed to an allowance
/// or a network problem: a 403 whose code is none of the allowance ones, which
/// the transport reports as `Unexpected(FORBIDDEN)`.
fn is_key_refusal(error: &AppError) -> bool {
    matches!(error, AppError::Unexpected(StatusCode::FORBIDDEN))
}

/// IG's `errorCode` from an error body, for logs: the code only, never the
/// body, and only when it looks like one (`error.security.api-key-disabled`).
fn ig_error_code(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = value.get("errorCode")?.as_str()?;
    let plausible = !code.is_empty()
        && code.len() <= 120
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    plausible.then(|| code.to_string())
}

/// The most characters kept of the body of a refused request.
const REFUSED_BODY_MAX: usize = 2048;

/// The longest that the body of a refused request is waited for. Its status already says
/// that it failed, so a slow body must not hold the caller.
const REFUSED_BODY_WAIT: Duration = Duration::from_secs(2);

/// The longest that the body of a 401 or a 403 is waited for. It decides which error is
/// returned, so it gets longer than [`REFUSED_BODY_WAIT`]: an allowance or an expired
/// token whose code arrives late must not look like an ordinary refusal.
const DECIDING_BODY_WAIT: Duration = Duration::from_secs(10);

/// The start of a body: what arrives within `wait`, until it ends, its read fails or it
/// has `enough` bytes. What arrived before a failure or the limit is kept.
async fn start_of_body(mut response: Response, wait: Duration, enough: usize) -> String {
    let mut bytes = Vec::new();
    let reading = async {
        while bytes.len() < enough {
            match response.chunk().await {
                Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
                Ok(None) | Err(_) => break,
            }
        }
    };
    if tokio::time::timeout(wait, reading).await.is_err() {
        debug!("the body of a refused request did not end in time");
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// What the last answers that refused a request said, for the caller to read.
#[derive(Default)]
pub(crate) struct Refusals {
    /// IG's code in the last 401 that became [`AppError::Unauthorized`].
    pub(crate) unauthorized: LastRefusal<Option<String>>,
    /// The body of the last 403 that became `Unexpected(FORBIDDEN)`.
    pub(crate) forbidden: LastRefusal<Option<String>>,
    /// The status and the body of the last 4xx that became `Unexpected`.
    pub(crate) refused: LastRefusal<(StatusCode, String)>,
}

impl Refusals {
    /// Keep the start of the `body` of a 4xx returned as `Unexpected(status)`.
    fn record_body(&self, status: StatusCode, body: &str) {
        let body: String = body.chars().take(REFUSED_BODY_MAX).collect();
        if status == StatusCode::FORBIDDEN {
            self.forbidden
                .record((!body.is_empty()).then(|| body.clone()));
        }
        self.refused.record((status, body));
    }
}

/// What one answer said, with its time.
#[derive(Default)]
pub(crate) struct LastRefusal<T>(StdMutex<Option<(Instant, T)>>);

impl<T: Clone> LastRefusal<T> {
    fn record(&self, said: T) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), said));
    }

    pub(crate) fn get(&self) -> Option<(Instant, T)> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The two budgets every physical request has to pass.
///
/// IG meters an allowance per API key *and* one per account, and a pool draws
/// on both at once: the key's own bucket and the account bucket its keys share.
/// Both are charged per HTTP request actually sent — logins, token refreshes
/// and retries included — because that is what IG counts.
#[derive(Clone, Copy)]
pub struct Pacing<'a> {
    /// The budget of the API key serving this request.
    pub key: &'a RateLimiter,
    /// The budget shared by every key of the account, when one is configured.
    pub account: Option<&'a RateLimiter>,
}

impl<'a> Pacing<'a> {
    /// Pacing against one key only, with no account-wide budget.
    #[must_use]
    pub const fn key_only(key: &'a RateLimiter) -> Self {
        Self { key, account: None }
    }

    /// Takes an account token, if an account budget is configured.
    ///
    /// Called immediately before the send and never earlier: taken at selection
    /// time it would be held across a wait of up to a full period, letting
    /// permits pile up and burst past the ceiling once the waits resolve.
    ///
    /// Non-trading and historical traffic charge the **same** bucket, because
    /// IG's per-account non-trading allowance is one budget: giving each class
    /// its own account bucket would let `/prices` and market data each run to
    /// 30/min and together exceed it. Trading does not charge it at all — IG
    /// meters order traffic against a separate trading allowance, and pacing it
    /// against the non-trading ceiling would throttle orders behind bulk reads.
    async fn charge_account(&self, class: RateLimitClass) {
        if class == RateLimitClass::Trading {
            return;
        }
        if let Some(account) = self.account {
            // One flat bucket: the class is deliberately collapsed.
            account.wait_for(RateLimitClass::NonTrading).await;
        }
    }
}

/// IG's documented non-trading ceiling for one account.
///
/// Measurement never reached it — four keys sustained 32/min with no rejection —
/// but it is the published limit, so the pool paces below it rather than
/// discovering it in production.
const ACCOUNT_MAX_REQUESTS_PER_MINUTE: u32 = 30;

/// The window [`ACCOUNT_MAX_REQUESTS_PER_MINUTE`] is measured over.
const ACCOUNT_PERIOD_SECONDS: u64 = 60;

/// Renders an API key for logs as its first eight characters.
///
/// Enough to tell the pool's keys apart when reading a trace, never enough to
/// use: an API key is a secret and must not reach the logs in full.
fn redact_key(api_key: &str) -> String {
    let head: String = api_key.chars().take(8).collect();
    format!("{head}…")
}

impl KeySlot {
    /// Whether this slot is currently skipped because IG rejected its key.
    fn in_cooldown(&self) -> bool {
        let guard = match self.cooldown_until.lock() {
            Ok(g) => g,
            // A poisoned mutex only ever held an `Option<Instant>`, so treating
            // the slot as available is safe and keeps the pool usable.
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.is_some_and(|until| Instant::now() < until)
    }

    /// When this slot's cooldown ends, if it is in one.
    fn cooldown_deadline(&self) -> Option<Instant> {
        let guard = match self.cooldown_until.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.filter(|&until| Instant::now() < until)
    }

    /// Marks the key as exhausted for [`KEY_COOLDOWN`].
    fn mark_exhausted(&self) {
        self.park_for(KEY_COOLDOWN);
    }

    /// Parks the key for [`KEY_REFUSED_COOLDOWN`] after IG refused its login.
    fn mark_refused(&self) {
        self.park_for(KEY_REFUSED_COOLDOWN);
        warn!(
            key = %redact_key(&self.api_key),
            cooldown_secs = KEY_REFUSED_COOLDOWN.as_secs(),
            "IG refused this API key's login; parking it and using the pool's other keys"
        );
    }

    fn park_for(&self, cooldown: Duration) {
        let until = Instant::now() + cooldown;
        match self.cooldown_until.lock() {
            Ok(mut g) => *g = Some(until),
            Err(poisoned) => *poisoned.into_inner() = Some(until),
        }
    }
}

/// Builds each persistent transport with the same common settings. Keeping the
/// standard transport unchanged preserves read redirects and protocol retries.
#[must_use = "builders do nothing unless .build() is called"]
fn transport_builder(policy: RequestPolicy) -> reqwest::ClientBuilder {
    let builder = HttpInternalClient::builder().user_agent(USER_AGENT);
    match policy {
        RequestPolicy::Standard => builder,
        RequestPolicy::SingleAttempt => builder
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none()),
    }
}

impl HttpClient {
    /// Creates a new client and performs initial authentication
    ///
    /// # Arguments
    /// * `config` - Configuration containing credentials and API settings
    ///
    /// # Returns
    /// * `Ok(Client)` - Authenticated client ready to use
    /// * `Err(AppError)` - If authentication fails
    ///
    /// # Errors
    /// Returns [`AppError::Network`] if the underlying `reqwest` client cannot
    /// be built (e.g. the system TLS backend fails to initialize), or any
    /// [`AppError`] surfaced by the initial [`Auth::login`] call.
    pub async fn new(config: Config) -> Result<Self, AppError> {
        let config = Arc::new(config);

        // Create HTTP client and rate limiter first
        let http_client = transport_builder(RequestPolicy::Standard).build()?;
        let single_attempt_client = transport_builder(RequestPolicy::SingleAttempt).build()?;
        // Build the pool first: every slot owns a single-key `Config`, so the
        // client's own `Auth` is the primary slot's rather than one built from the raw
        // config, whose `api_key` may be the whole comma-separated list.
        let account_limiter = Self::build_account_limiter(&config.credentials.account_id);
        let selected = Arc::new(StdMutex::new(SelectedAccount {
            id: config.credentials.account_id.clone(),
            limiter: account_limiter.clone(),
        }));
        let (auth, pool) = Self::build_pool(&config, &account_limiter)?;

        // Log in on the first key that will have us: an allowance rejection on
        // one key says nothing about the others, so construction rotates too
        // rather than failing on slot 0. Whichever key answered becomes the
        // primary, so the session this client exposes is one that exists.
        let primary = Self::login_any(&pool).await?;
        let auth = pool
            .get(primary)
            .map_or_else(|| auth.clone(), |slot| slot.auth.clone());

        Ok(Self {
            auth,
            http_client,
            single_attempt_client,
            config,
            pool,
            selected,
            primary: AtomicUsize::new(primary),
            cursor: AtomicUsize::new(0),
            park_lock: StdMutex::new(()),
            switch_lock: AsyncMutex::new(()),
        })
    }

    /// Creates a new client without performing initial authentication
    ///
    /// # Errors
    /// Returns `AppError::Network` if the HTTP client cannot be constructed.
    pub fn new_lazy(config: Config) -> Result<Self, AppError> {
        let config = Arc::new(config);

        // Create HTTP client and rate limiter first
        let http_client = transport_builder(RequestPolicy::Standard).build()?;
        let single_attempt_client = transport_builder(RequestPolicy::SingleAttempt).build()?;
        // Same as `new`: the client's `Auth` is the pool's first slot, never an
        // `Auth` built from a config whose `api_key` is the whole pool list.
        let account_limiter = Self::build_account_limiter(&config.credentials.account_id);
        let selected = Arc::new(StdMutex::new(SelectedAccount {
            id: config.credentials.account_id.clone(),
            limiter: account_limiter.clone(),
        }));
        let (auth, pool) = Self::build_pool(&config, &account_limiter)?;

        Ok(Self {
            auth,
            http_client,
            single_attempt_client,
            config,
            pool,
            selected,
            primary: AtomicUsize::new(0),
            cursor: AtomicUsize::new(0),
            park_lock: StdMutex::new(()),
            switch_lock: AsyncMutex::new(()),
        })
    }

    /// Creates a lazy fixture client with an isolated account quota.
    ///
    /// Rebuild the auth pool as well as request pacing before any request, so
    /// login and data traffic share the same injected quota. Production builds
    /// expose no override and retain the fixed per-account allowance.
    #[cfg(test)]
    pub(crate) fn new_lazy_with_test_account_limiter(
        config: Config,
        account_limiter: RateLimiter,
    ) -> Result<Self, AppError> {
        let mut client = Self::new_lazy(config)?;
        let (auth, pool) = Self::build_pool(&client.config, &account_limiter)?;
        client.auth = auth;
        client.pool = pool;
        client.selected = Arc::new(StdMutex::new(SelectedAccount {
            id: client.config.credentials.account_id.clone(),
            limiter: account_limiter,
        }));
        Ok(client)
    }

    /// Builds one [`KeySlot`] per API key declared in the configuration.
    ///
    /// Every slot — the first included — gets a `Config` carrying **only its own
    /// key**. The first slot used to reuse the caller's `Auth`, which had been
    /// built from the original config: with a pool configured, that `Auth`
    /// carried the whole comma-separated list as its `api_key` and sent it as
    /// one 3 KB `X-IG-API-KEY` header, which IG answers with 403. The list is a
    /// pool specification, never a credential.
    ///
    /// Each key's session and its data requests share one limiter, because IG
    /// meters the login against the same per-key allowance as everything else.
    ///
    /// # Errors
    /// Returns [`AppError::Network`] if a key's [`Auth`] cannot be built.
    /// # Returns
    ///
    /// The pool and the first slot's [`Auth`], which the client adopts as its
    /// own. Returning it here is what guarantees the client never holds an
    /// `Auth` built from the raw multi-key config.
    fn build_pool(
        config: &Arc<Config>,
        account_limiter: &RateLimiter,
    ) -> Result<(Arc<Auth>, Vec<KeySlot>), AppError> {
        let keys = config.credentials.api_keys();
        // An empty list means the value held no usable key; keep the raw value
        // so the failure surfaces as IG rejecting it, not as an empty pool.
        let keys = if keys.is_empty() {
            vec![config.credentials.api_key.clone()]
        } else {
            keys
        };

        let mut first_auth: Option<Arc<Auth>> = None;
        let mut pool = Vec::with_capacity(keys.len());
        for key in &keys {
            let mut key_config = (**config).clone();
            key_config.credentials.api_key = key.clone();
            let key_config = Arc::new(key_config);

            let key_limiter = RateLimiter::new(&key_config.rate_limiter);
            let key_auth = Arc::new(Auth::with_limiters(
                key_config,
                key_limiter.clone(),
                account_limiter.clone(),
            )?);
            if first_auth.is_none() {
                first_auth = Some(key_auth.clone());
            }
            pool.push(KeySlot {
                api_key: key.clone(),
                rate_limiter: key_limiter,
                auth: key_auth,
                cooldown_until: Arc::new(StdMutex::new(None)),
            });
        }

        if pool.len() > 1 {
            debug!(keys = pool.len(), "API key pool enabled");
        }

        // `keys` is non-empty by construction above, so the loop ran at least
        // once and `first_auth` is set; the fallback keeps this total without a
        // panic.
        let auth = match first_auth {
            Some(auth) => auth,
            None => Arc::new(Auth::with_limiters(
                config.clone(),
                RateLimiter::new(&config.rate_limiter),
                account_limiter.clone(),
            )?),
        };
        Ok((auth, pool))
    }

    /// Builds the pool-wide budget that models IG's per-account ceiling.
    ///
    /// Modelled directly as IG documents it — 30 requests per 60 seconds — not
    /// derived from the per-key configuration: the account ceiling is a property
    /// of the account, and scaling it by the configured period made a shorter
    /// period silently raise it. The burst is one, so the allowance is spent
    /// evenly instead of discharging thirty requests at once and then stalling.
    ///
    /// Shared per process **and per account**: every `HttpClient` built for the
    /// same `account_id` gets the same bucket, so two clients in one service do
    /// not each pace to the full ceiling.
    ///
    /// **It does not coordinate across processes.** Two services authenticating
    /// the same IG account hold two buckets and together exceed the ceiling.
    /// Enforcing it across services needs a distributed limiter, or an account
    /// per service — which is the arrangement this codebase actually uses.
    fn build_account_limiter(account_id: &str) -> RateLimiter {
        static ACCOUNT_LIMITERS: OnceLock<StdMutex<HashMap<String, RateLimiter>>> = OnceLock::new();

        let registry = ACCOUNT_LIMITERS.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut guard = match registry.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .entry(account_id.to_string())
            .or_insert_with(|| {
                RateLimiter::new(&RateLimiterConfig {
                    max_requests: ACCOUNT_MAX_REQUESTS_PER_MINUTE,
                    period_seconds: ACCOUNT_PERIOD_SECONDS,
                    burst_size: 1,
                })
            })
            .clone()
    }

    /// Logs in on the first key of the pool that accepts us.
    ///
    /// A key whose allowance is exhausted rejects the login, which says nothing
    /// about the other keys; failing construction on slot 0 would throw the
    /// whole pool away over one spent key.
    ///
    /// # Returns
    ///
    /// The index of the slot that authenticated. The caller adopts it as the
    /// client's primary: leaving `auth` on a key that could not log in would
    /// point streaming, `ws_info` and trading at the exhausted key.
    ///
    /// # Errors
    /// Returns the last key's error when no key could authenticate.
    async fn login_any(pool: &[KeySlot]) -> Result<usize, AppError> {
        let mut last: Option<AppError> = None;
        for (index, slot) in pool.iter().enumerate() {
            match slot.auth.login().await {
                Ok(_) => return Ok(index),
                Err(e @ AppError::ApiKeyAllowanceExceeded) => {
                    slot.mark_exhausted();
                    warn!(
                        key = %redact_key(&slot.api_key),
                        "API key allowance exhausted at login, trying the next key"
                    );
                    last = Some(e);
                }
                Err(e) if is_key_refusal(&e) && Self::may_park_in(pool, index) => {
                    slot.mark_refused();
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or(AppError::ApiKeyAllowanceExceeded))
    }

    /// Reserves a token from a usable key, waiting only if every key is empty.
    ///
    /// This is the proactive half of the pool: a key is left before it is
    /// rejected, not after. It returns the index of a slot whose limiter has
    /// already given up one token, so the caller owes exactly one request and
    /// must not pace it again.
    ///
    /// Trading never spreads. Order traffic is metered against the account, so
    /// rotating buys nothing, and keeping it on one key keeps a position's
    /// requests inside one session — which is what makes a reconciliation
    /// possible. Trading therefore always uses the primary slot and does not
    /// touch the cursor.
    ///
    /// For everything else, selection starts at a shared round-robin cursor so
    /// concurrent callers walk the pool from different points instead of piling
    /// onto the first key. It runs in two passes so that serving one request
    /// never authenticates the whole pool: first the keys that already hold a
    /// session, then — only if none of those had a token — a single key that
    /// still has to log in. When nothing can serve, the pool waits on every
    /// candidate at once and takes whichever refills first.
    ///
    /// # Returns
    ///
    /// The reserved slot's index, or `None` when every candidate was already
    /// tried for this request.
    ///
    /// # Errors
    ///
    /// Returns whatever [`Auth::get_session`] reports when the chosen key
    /// cannot authenticate, unless that is a per-key allowance rejection: that
    /// one parks the key and moves on, because another key can still serve.
    async fn reserve_slot(
        &self,
        class: RateLimitClass,
        tried: &[usize],
    ) -> Result<Option<usize>, AppError> {
        // Trading stays pinned to one slot, so two consecutive orders always
        // travel on the same key and the same session.
        if class == RateLimitClass::Trading {
            let primary = self.primary_index();
            if tried.contains(&primary) {
                return Ok(None);
            }
            self.pool[primary].rate_limiter.reserve(class).await;
            return match self.pool[primary].auth.get_session().await {
                Ok(_) => Ok(Some(primary)),
                Err(e) if is_key_refusal(&e) && self.try_park_refused(primary) => {
                    // The primary's key is refused: orders would keep failing on
                    // it, so it is parked and trading moves to a key that logs in.
                    self.trading_fallback(class, primary, tried, e).await
                }
                Err(e) => Err(e),
            };
        }

        let len = self.pool.len();
        let start = self.cursor.fetch_add(1, Ordering::Relaxed);

        let candidates: Vec<usize> = (0..len)
            .map(|offset| start.wrapping_add(offset) % len)
            .filter(|i| !tried.contains(i))
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }

        // Pass 1: keys that can send without logging in first.
        for &i in &candidates {
            let slot = &self.pool[i];
            if slot.in_cooldown() || !slot.auth.has_ready_session().await {
                continue;
            }
            if slot.rate_limiter.try_reserve(class) {
                // An already-authenticated key is just as valid a primary as one
                // that had to log in. Promoting only in pass 2 left trading and
                // streaming pointing at a parked primary whenever the fallback
                // happened to hold a session already.
                self.promote_primary_if_needed(i);
                return Ok(Some(i));
            }
        }

        // Pass 2: at most one key is authenticated, and only when no ready key
        // had a token. A login that hits this key's allowance parks it and the
        // next candidate is tried, rather than burning three backoffs here.
        for &i in &candidates {
            let slot = &self.pool[i];
            if slot.in_cooldown() || slot.auth.has_ready_session().await {
                continue;
            }
            match slot.auth.get_session().await {
                Ok(_) => {}
                Err(AppError::ApiKeyAllowanceExceeded) if self.pool.len() > 1 => {
                    slot.mark_exhausted();
                    warn!(
                        key = %redact_key(&slot.api_key),
                        "API key allowance exhausted during login, trying another key"
                    );
                    continue;
                }
                // Parks the key when another is still usable (see `try_park_refused`).
                Err(e) if is_key_refusal(&e) && self.try_park_refused(i) => continue,
                Err(e) => return Err(e),
            }
            // This key just proved it can authenticate. If the incumbent primary
            // cannot, hand it over: on the lazy path this is the only moment the
            // client learns which key works, and trading and streaming follow
            // the primary.
            self.promote_primary_if_needed(i);
            if slot.rate_limiter.try_reserve(class) {
                return Ok(Some(i));
            }
            // Authenticated but out of tokens: fall through to the wait below
            // rather than logging in yet another key.
            break;
        }

        // Nothing can serve now. Wait on the keys that are not cooling down; if
        // every one of them is, wait out the shortest cooldown first so the
        // pool honours it instead of hammering a key IG has already refused.
        let live: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&i| !self.pool[i].in_cooldown())
            .collect();

        let waiting = if live.is_empty() {
            if let Some(until) = candidates
                .iter()
                .filter_map(|&i| self.pool[i].cooldown_deadline())
                .min()
            {
                let now = Instant::now();
                // Every key left is parked, and the soonest back is a refused
                // one: waiting an hour inside a request helps nobody, so fail
                // as a refused login would have.
                if until > now + KEY_COOLDOWN {
                    return Err(AppError::Unexpected(StatusCode::FORBIDDEN));
                }
                if until > now {
                    debug!(
                        wait_ms = (until - now).as_millis(),
                        "every key is cooling down"
                    );
                    tokio::time::sleep(until - now).await;
                }
            }
            candidates
        } else {
            live
        };

        // Prefer keys that already hold a session: if one of those refills
        // first, serving this request costs no extra login.
        let mut ready = Vec::with_capacity(waiting.len());
        for &i in &waiting {
            if self.pool[i].auth.has_ready_session().await {
                ready.push(i);
            }
        }
        let waiting = if ready.is_empty() { waiting } else { ready };

        let waits: Vec<_> = waiting
            .iter()
            .map(|&i| {
                let slot = &self.pool[i];
                Box::pin(async move {
                    slot.rate_limiter.reserve(class).await;
                    i
                })
            })
            .collect();

        let (winner, _, _) = futures::future::select_all(waits).await;

        // The winner's token is already spent, so a login failure here does cost
        // it. Establishing the session earlier is not possible: which key wins
        // is only known once one refills.
        if let Err(e) = self.pool[winner].auth.get_session().await {
            if is_key_refusal(&e) && self.try_park_refused(winner) {
                let mut tried = tried.to_vec();
                tried.push(winner);
                return Box::pin(self.reserve_slot(class, &tried)).await;
            }
            return Err(e);
        }
        self.promote_primary_if_needed(winner);
        Ok(Some(winner))
    }

    /// Moves trading off a refused primary: the first other key that logs in
    /// becomes the primary and serves the order. Keys refused on the way are
    /// parked, except the last usable one; with none left, `refusal` is
    /// returned as the primary's own failure would have been.
    async fn trading_fallback(
        &self,
        class: RateLimitClass,
        refused: usize,
        tried: &[usize],
        refusal: AppError,
    ) -> Result<Option<usize>, AppError> {
        for i in 0..self.pool.len() {
            let slot = &self.pool[i];
            if i == refused || tried.contains(&i) || slot.in_cooldown() {
                continue;
            }
            match slot.auth.get_session().await {
                Ok(_) => {
                    self.promote_primary_if_needed(i);
                    slot.rate_limiter.reserve(class).await;
                    return Ok(Some(i));
                }
                Err(e) if is_key_refusal(&e) && self.try_park_refused(i) => {}
                Err(e) => return Err(e),
            }
        }
        Err(refusal)
    }

    /// Gets WebSocket connection information for Lightstreamer, reusing the
    /// cached session and the currently selected account snapshot.
    ///
    /// For OAuth (v3) clients, both the `GET /session?fetchSessionTokens=true`
    /// request and the returned [`WebsocketInfo`] use the selected account from
    /// [`Self::switch_account`] rather than the initial login account. Existing
    /// Lightstreamer subscriptions keep the identity they were created with;
    /// newly created streamers use the selected account.
    ///
    /// # Returns
    /// * `Ok(WebsocketInfo)` - Server endpoint, authentication tokens, and
    ///   account ID for the current session.
    /// * `Err(AppError)` - If session retrieval (login / refresh) fails.
    ///
    /// # Errors
    /// Returns [`AppError`] when the session cannot be retrieved.
    pub async fn ws_info(&self) -> Result<WebsocketInfo, AppError> {
        let (selected_account, account_limiter) = self.selected_account();
        self.primary_auth()
            .ws_info_for_account(Some(&selected_account), Some(&account_limiter))
            .await
    }

    /// Gets WebSocket connection information for Lightstreamer
    ///
    /// # Returns
    /// * `WebsocketInfo` containing server endpoint, authentication tokens, and account ID
    #[deprecated(
        note = "use ws_info() which reuses the cached session and returns a typed error instead of a default-on-error WebsocketInfo"
    )]
    pub async fn get_ws_info(&self) -> WebsocketInfo {
        self.ws_info().await.unwrap_or_default()
    }

    /// Makes a GET request
    pub async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        version: Option<u8>,
    ) -> Result<T, AppError> {
        self.request(Method::GET, path, None::<()>, version).await
    }

    /// Makes a POST request
    pub async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: B,
        version: Option<u8>,
    ) -> Result<T, AppError> {
        self.request(Method::POST, path, Some(body), version).await
    }

    /// Makes a PUT request
    pub async fn put<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: B,
        version: Option<u8>,
    ) -> Result<T, AppError> {
        self.request(Method::PUT, path, Some(body), version).await
    }

    /// Makes a DELETE request
    pub async fn delete<T: DeserializeOwned>(
        &self,
        path: &str,
        version: Option<u8>,
    ) -> Result<T, AppError> {
        self.request(Method::DELETE, path, None::<()>, version)
            .await
    }

    /// Makes a POST request with _method: DELETE header
    ///
    /// This is required by IG API for closing positions, as they don't support
    /// DELETE requests with a body. Instead, they use POST with a special header.
    /// Uses [`RequestPolicy::SingleAttempt`], including for authentication errors.
    ///
    /// # Arguments
    /// * `path` - API endpoint path
    /// * `body` - Request body to send
    /// * `version` - API version to use
    ///
    /// # Returns
    /// Deserialized response of type T
    ///
    /// # Errors
    /// Returns the initial session, HTTP, or response parsing error without
    /// replaying the close. A failure after sending requires reconciliation.
    #[must_use = "a failed close may require reconciliation"]
    pub async fn post_with_delete_method<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: B,
        version: Option<u8>,
    ) -> Result<T, AppError> {
        // IG requires POST + `_method: DELETE` for position closes; it rejects a
        // DELETE with a body. Keep that override and the single-attempt policy
        // together so a close cannot fall back to the read replay contract.
        self.request_with_headers(
            Method::POST,
            path,
            Some(body),
            version,
            &[("_method", "DELETE")],
            RequestPolicy::SingleAttempt,
        )
        .await
    }

    /// Makes a request with a custom API version and safe trading defaults.
    ///
    /// Known trading mutations and percent-escaped mutation paths use
    /// [`RequestPolicy::SingleAttempt`]. Other requests retain finite retries
    /// and one authentication replay.
    ///
    /// # Errors
    /// Returns a session, HTTP, or response parsing error. A mutation error
    /// after sending leaves the broker outcome unknown.
    pub async fn request<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<B>,
        version: Option<u8>,
    ) -> Result<T, AppError> {
        self.request_with_policy(method, path, body, version, RequestPolicy::Standard)
            .await
    }

    /// Makes a request with an explicit policy for retries and replay.
    ///
    /// [`RequestPolicy::SingleAttempt`] also disables HTTP redirects and
    /// protocol retries in the persistent underlying transport. Initial login
    /// or proactive refresh may occur before the business request is sent.
    /// Known trading mutations and percent-escaped mutation paths cannot opt
    /// out of this policy by requesting [`RequestPolicy::Standard`]. Escaped
    /// endpoints are conservative because server decoding rules can differ;
    /// their rate class still depends on the recognizable canonical URL path.
    /// Rate limiting applies to either policy.
    ///
    /// # Errors
    /// Returns the session, HTTP, or parsing error. Single-attempt requests
    /// return 401 errors without a forced refresh or replay; after any send,
    /// the caller must reconcile an uncertain broker outcome before resubmitting.
    #[must_use = "a failed mutation may require reconciliation"]
    pub async fn request_with_policy<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<B>,
        version: Option<u8>,
        policy: RequestPolicy,
    ) -> Result<T, AppError> {
        self.request_with_headers(method, path, body, version, &[], policy)
            .await
    }

    /// Shares policy enforcement and parsing with the POST-close header path.
    #[allow(clippy::too_many_arguments)]
    async fn request_with_headers<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<B>,
        version: Option<u8>,
        extra_headers: &[(&str, &str)],
        policy: RequestPolicy,
    ) -> Result<T, AppError> {
        // The refresh-and-replay lives in `request_internal`, which knows which
        // slot's session IG rejected. Refreshing here would always refresh slot
        // 0, so an expired token on any other key of the pool would be replayed
        // unchanged and fail again.
        let response = self
            .request_internal(method, path, &body, version, extra_headers, policy)
            .await?;
        self.parse_response(response).await
    }

    /// Selects a session and enforces policy across retries, rotation and replay.
    #[allow(clippy::too_many_arguments)]
    async fn request_internal<B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: &Option<B>,
        version: Option<u8>,
        extra_headers: &[(&str, &str)],
        policy: RequestPolicy,
    ) -> Result<Response, AppError> {
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            let path = path.trim_start_matches('/');
            format!("{}/{}", self.config.rest_api.base_url, path)
        };

        // Parse through reqwest without sending, preserving its typed URL error.
        // Classify and dispatch the same canonical destination: dot segments or
        // a configured base path must not hide a trading endpoint. Host names,
        // query values and fragments do not determine the endpoint's class.
        let url = self
            .http_client
            .request(method.clone(), url)
            .build()?
            .url()
            .clone();
        let class = classify_endpoint(&method, url.path());
        // Servers differ in how they decode percent-escaped endpoint aliases.
        // Keep encoded mutations single-attempt even when their route is not
        // recognizable locally; never decode/change a caller's deal identifier.
        let encoded_mutation = matches!(method, Method::POST | Method::PUT | Method::DELETE)
            && url.path().contains('%');
        // Enforce the trading default here as well as at service call sites:
        // callers of public verb helpers cannot weaken it accidentally.
        let policy = if class == RateLimitClass::Trading || encoded_mutation {
            RequestPolicy::SingleAttempt
        } else {
            policy
        };

        // Only non-trading REST rotates. Order placement, amendment and closure
        // stay on one key: they are metered against the account, not the key, so
        // moving them buys nothing and would spread order traffic over sessions
        // that a reconciliation has to tell apart afterwards.
        let may_rotate = policy == RequestPolicy::Standard
            && class == RateLimitClass::NonTrading
            && self.pool.len() > 1;

        let mut tried: Vec<usize> = Vec::with_capacity(self.pool.len());
        // One replay after a forced refresh, never a loop of them.
        let mut replayed = false;
        // The slot a replay must go back to. Re-entering the selector instead
        // would let the round-robin hand the replay to a *different* key, so
        // the session that was just refreshed would go unused and a second
        // invalidated key would burn the single replay.
        let mut replay_on: Option<usize> = None;

        loop {
            let idx = if let Some(pinned) = replay_on.take() {
                // Same key, and it still has to pay for its token.
                self.pool[pinned].rate_limiter.reserve(class).await;
                pinned
            } else if let Some(selected) = self.reserve_slot(class, &tried).await? {
                selected
            } else {
                // Every key has been tried for this request. The last attempt's
                // error was returned below, so reaching here means the pool ran
                // out of candidates without one; report the key-level rejection.
                return Err(AppError::ApiKeyAllowanceExceeded);
            };
            if !tried.contains(&idx) {
                tried.push(idx);
            }
            let slot = &self.pool[idx];

            // With another key left to try, a rejected request is cheaper to
            // move than to wait out this one's backoff, so the per-request retry
            // budget is dropped and rotation handles it.
            let rotate = may_rotate && tried.len() < self.pool.len();
            let retry = if rotate || policy == RequestPolicy::SingleAttempt {
                RetryConfig {
                    max_retry_count: Some(0),
                    retry_delay_secs: None,
                }
            } else {
                RetryConfig::default()
            };

            let (session, session_generation) = slot.auth.get_session_with_generation().await?;
            let result = self
                .request_on_slot(
                    slot,
                    &session,
                    &method,
                    url.as_str(),
                    body,
                    version,
                    extra_headers,
                    retry,
                    policy,
                )
                .await;

            match result {
                // Per-key allowance: this key is spent. Mark it either way, so a
                // key IG has just refused is not handed the next request even
                // when there is nowhere left to rotate for this one.
                Err(AppError::ApiKeyAllowanceExceeded) => {
                    slot.mark_exhausted();
                    if !rotate {
                        return Err(AppError::ApiKeyAllowanceExceeded);
                    }
                    warn!(
                        key = %redact_key(&slot.api_key),
                        of = self.pool.len(),
                        "API key allowance exhausted, rotating to another key"
                    );
                }
                // The session IG rejected belongs to this slot, so the refresh
                // has to happen on that slot - not on the client's own `auth`,
                // which is the primary and may be a different key entirely.
                //
                // Both 401 shapes are recoverable the same way. OAuth says
                // `oauth-token-invalid` and is obvious; a v2 session instead
                // just stops being accepted - IG invalidates CST /
                // X-SECURITY-TOKEN when the account is switched or the same
                // account authenticates elsewhere - and says nothing the client
                // can pattern-match. Until now only the OAuth case re-logged in,
                // so a v2 session that IG had killed was reused forever: the
                // local clock still considered it valid (v2 lasts six hours), so
                // nothing refreshed it, and every request returned 401 without
                // ever attempting to authenticate again.
                //
                // Passing `session_generation` collapses concurrent 401s on the
                // same invalidated session into a single re-authentication.
                Err(AppError::OAuthTokenExpired | AppError::Unauthorized)
                    if policy == RequestPolicy::Standard && !replayed =>
                {
                    warn!(
                        key = %redact_key(&slot.api_key),
                        "session rejected by IG, re-authenticating this key and replaying once"
                    );
                    slot.auth
                        .force_refresh_if_unchanged(session_generation)
                        .await?;
                    replayed = true;
                    // Pin the replay to this slot: it is the one whose session
                    // was just re-established.
                    replay_on = Some(idx);
                }
                // Account and trading allowances belong to the account every key
                // authenticates, and a bare 429 does not say which budget ran
                // out. None of them justify burning another key.
                other => return other,
            }
        }
    }

    /// Issues one request through a specific key slot: its session, its API key
    /// and its own rate-limiter budget.
    ///
    /// The caller has already reserved this slot's token, so the send does not
    /// pace itself again. The session is resolved *before* that token is put on
    /// the wire, so a failed login costs only the login request it made — never
    /// an extra token for a data request that is never sent.
    #[allow(clippy::too_many_arguments)]
    async fn request_on_slot<B: Serialize>(
        &self,
        slot: &KeySlot,
        session: &Session,
        method: &Method,
        url: &str,
        body: &Option<B>,
        version: Option<u8>,
        extra_headers: &[(&str, &str)],
        retry: RetryConfig,
        policy: RequestPolicy,
    ) -> Result<Response, AppError> {
        // Account and its budget are read together, so a request never pairs one
        // account's header with another account's bucket.
        let (selected_account, account_limiter) = self.selected_account();

        let version_owned = version.unwrap_or(1).to_string();
        let auth_header_value;

        // Borrow from the slot and the owned `session`, both of which outlive
        // this function, so no api_key / cst / token clone is needed to build
        // the header tuples.
        let mut headers = vec![
            ("X-IG-API-KEY", slot.api_key.as_str()),
            ("Content-Type", "application/json; charset=UTF-8"),
            ("Accept", "application/json; charset=UTF-8"),
            ("Version", version_owned.as_str()),
        ];
        headers.extend_from_slice(extra_headers);

        if let Some(oauth) = &session.oauth_token {
            auth_header_value = format!("Bearer {}", oauth.access_token);
            headers.push(("Authorization", auth_header_value.as_str()));
            // v3 selects the account per request, and the value comes from the
            // client's shared state rather than the session: a re-login or a
            // token refresh rebuilds the session from IG's default account and
            // would otherwise silently undo a switch.
            headers.push(("IG-ACCOUNT-ID", selected_account.as_str()));
        } else if let (Some(cst_val), Some(token_val)) = (&session.cst, &session.x_security_token) {
            headers.push(("CST", cst_val.as_str()));
            headers.push(("X-SECURITY-TOKEN", token_val.as_str()));
        }

        let transport = match policy {
            RequestPolicy::Standard => &self.http_client,
            RequestPolicy::SingleAttempt => &self.single_attempt_client,
        };
        send_paced(
            transport,
            Pacing {
                key: &slot.rate_limiter,
                account: Some(&account_limiter),
            },
            method.clone(),
            url,
            headers,
            body,
            retry,
            true,
            Some(slot.auth.refusals()),
        )
        .await
    }

    /// Deserializes a successful HTTP response body into the target DTO,
    /// attaching request context when parsing fails.
    ///
    /// On a deserialization failure the returned [`AppError::Deserialization`]
    /// names the endpoint URL, the HTTP status, and the serde error, so DTO
    /// drift is diagnosable instead of surfacing as a bare serde message.
    ///
    /// For non-`/session` endpoints a truncated body snippet is appended to the
    /// message. The `/session` endpoints are auth-adjacent — their bodies can
    /// carry credentials / CST / X-SECURITY-TOKEN / OAuth tokens — so their body
    /// is deliberately never echoed into the error (status + URL + serde error
    /// only).
    ///
    /// # Errors
    /// Returns [`AppError::Network`] if the body cannot be read, and
    /// [`AppError::Deserialization`] if the body cannot be parsed into `T`.
    async fn parse_response<T: DeserializeOwned>(&self, response: Response) -> Result<T, AppError> {
        let status = response.status();
        let url = response.url().clone();
        // Buffer the body once so a parse failure can be reported with context;
        // `json()` would consume the body and leave nothing to snippet.
        let text = response.text().await?;

        serde_json::from_str(&text).map_err(|e| {
            // `/session` bodies are auth-adjacent and may carry tokens: never
            // echo them. Every other endpoint gets a truncated snippet to help
            // diagnose DTO drift against the real IG payload.
            if is_auth_endpoint(url.path()) {
                AppError::Deserialization(format!("failed to deserialize {url} ({status}): {e}"))
            } else {
                let snippet = truncate_body_snippet(&text);
                AppError::Deserialization(format!(
                    "failed to deserialize {url} ({status}): {e}; body: {snippet}"
                ))
            }
        })
    }

    /// Switches every subsequent request to a different trading account.
    ///
    /// The two authentication models need different work, because they keep the
    /// account in different places.
    ///
    /// On **v3** the account is not part of the session: an OAuth token
    /// identifies the client and the account is chosen per request through
    /// `IG-ACCOUNT-ID`. Switching is therefore a single update of the client's
    /// shared state — no request, no session touched, and cold keys stay cold.
    /// It survives re-login and refresh for the same reason: nothing rebuilt
    /// from IG's response can overwrite it.
    ///
    /// On **v2** the account lives in the session, and IG re-issues its tokens
    /// on `PUT /session`. That is per key, so a multi-key pool is refused rather
    /// than spending one request per key against the allowance the pool exists
    /// to protect.
    ///
    /// Either way the account and its account-wide budget move together and
    /// atomically: a concurrent request sees the old pair or the new one, never
    /// a mix.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::InvalidInput`] when `default_account` is `Some(true)`
    /// — making an account the login default is a v2 account-management
    /// operation this client does not perform, and silently ignoring the flag
    /// would leave the caller believing it happened — and when a v2 client holds
    /// more than one API key. Otherwise returns whatever
    /// [`Auth::switch_account`] reports.
    pub async fn switch_account(
        &self,
        account_id: &str,
        default_account: Option<bool>,
    ) -> Result<(), AppError> {
        if default_account == Some(true) {
            return Err(AppError::InvalidInput(
                "default_account=true is not supported: making an account the \
                 login default is not performed by this client; pass None or \
                 Some(false) to switch for this client only"
                    .to_string(),
            ));
        }

        // Taken from the configuration, not from a cached session: on a lazy
        // client nothing has authenticated yet, and asking the session would
        // classify a v3 pool as v2 and refuse a switch that costs nothing.
        let is_oauth = self.config.api_version.unwrap_or(2) == 3;

        if !is_oauth && self.pool.len() > 1 {
            return Err(AppError::InvalidInput(
                "switch_account cannot be applied coherently to a multi-key v2 \
                 pool: each key holds the account in its own session, so this \
                 would cost one request per key; use api_version 3, which \
                 selects the account per request, or build one client per \
                 account"
                    .to_string(),
            ));
        }

        // Serialize the entire client-level switch (including the v2 `PUT
        // /session`, the selected-account/limiter swap, and per-slot effective
        // account updates) so concurrent switches cannot publish a cached
        // session for one account alongside an effective account for another.
        let _switch_guard = self.switch_lock.lock().await;

        if !is_oauth {
            // v2 carries the account in the session, so IG has to be told.
            self.primary_auth()
                .switch_account(account_id, default_account)
                .await?;
        }

        // Both models end here: the account in force, and the bucket metered
        // against it, are replaced under one lock. Keep every slot's effective
        // account in sync so refreshes and streaming token requests stay on the
        // selected account. Existing Lightstreamer subscriptions retain the
        // identity they were created with; new streamers will use `account_id`.
        let limiter = Self::build_account_limiter(account_id);
        {
            let mut guard = match self.selected.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.id = account_id.to_string();
            guard.limiter = limiter;
        }
        for slot in &self.pool {
            slot.auth.set_effective_account_id(account_id);
        }
        debug!(
            account = %crate::utils::id::mask_account_id(account_id),
            oauth = is_oauth,
            "account switched"
        );
        Ok(())
    }

    /// Gets the current session
    pub async fn get_session(&self) -> Result<Session, AppError> {
        self.primary_auth().get_session().await
    }

    /// Logs out every authenticated API key slot in the pool without logging
    /// into unused (cold) slots.
    ///
    /// Every warmed slot's local session is cleared even if one or more
    /// server-side revocations fail. If any revocation fails, the first error
    /// is returned after all warmed slots have been processed. Logout does not
    /// permanently close the client: any concurrent or subsequent request whose
    /// slot was cleared will transparently log in again.
    ///
    /// # Errors
    /// Returns the first [`AppError`] encountered while revoking warmed slots;
    /// all local sessions are cleared regardless.
    pub async fn logout(&self) -> Result<(), AppError> {
        let mut first_error: Option<AppError> = None;
        for slot in &self.pool {
            if let Err(err) = slot.auth.logout().await {
                warn!(
                    key = %redact_key(&slot.api_key),
                    error = %err,
                    "failed to revoke API key slot session on logout; local session cleared"
                );
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// The `errorCode` of the last 401 that a request or login of any key of this
    /// client returned as [`AppError::Unauthorized`]; `None` when there was none or
    /// it carried no code.
    ///
    /// Read it right after the error: with concurrent requests a later 401 replaces
    /// it, and a success does not clear it.
    #[must_use]
    pub fn last_unauthorized_code(&self) -> Option<String> {
        self.pool
            .iter()
            .filter_map(|slot| slot.auth.refusals().unauthorized.get())
            .max_by_key(|(at, _)| *at)
            .and_then(|(_, code)| code)
    }

    /// The body of the last 403 that a request or login of any key of this client
    /// returned as `AppError::Unexpected(StatusCode::FORBIDDEN)`, cut to its first
    /// 2048 characters; `None` when there was none or it had no body.
    ///
    /// Such a 403 may carry no `errorCode`, or come from a proxy in front of IG: the
    /// body is then the only reason given. This crate never logs it, and it is text of
    /// the server as it came: clean it before writing it anywhere. An allowance has its
    /// own error and is not kept here. When the body does not end within ten seconds, or
    /// its read fails, this is what had arrived.
    ///
    /// Read it right after the error: with concurrent requests a later 403 replaces
    /// it, and a success does not clear it.
    #[must_use]
    pub fn last_forbidden_body(&self) -> Option<String> {
        self.pool
            .iter()
            .filter_map(|slot| slot.auth.refusals().forbidden.get())
            .max_by_key(|(at, _)| *at)
            .and_then(|(_, body)| body)
    }

    /// The status and the body of the last 4xx that a request or login of any key of
    /// this client returned as `AppError::Unexpected`; `None` when there was none.
    ///
    /// The body is cut to its first 2048 characters. It is empty when the answer had
    /// none or did not send it in time. A 401, a 429 and the 403 of an allowance have
    /// their own errors and are not kept here.
    ///
    /// The same care as with [`last_forbidden_body`](Self::last_forbidden_body)
    /// applies: read it right after the error, and clean it before writing it anywhere.
    #[must_use]
    pub fn last_refused_body(&self) -> Option<(StatusCode, String)> {
        self.pool
            .iter()
            .filter_map(|slot| slot.auth.refusals().refused.get())
            .max_by_key(|(at, _)| *at)
            .map(|(_, refused)| refused)
    }

    /// Gets Auth reference
    ///
    /// This is the primary slot's `Auth`, which moves with the primary: the
    /// session this exposes is always one that authenticated.
    pub fn auth(&self) -> &Auth {
        self.primary_auth()
    }

    /// The account currently in force for every request.
    ///
    /// Read under the lock and cloned, so a concurrent switch cannot be observed
    /// half-applied: a request uses either the previous account with its budget
    /// or the new one with its own, never one paired with the other's.
    fn selected_account(&self) -> (String, RateLimiter) {
        let guard = match self.selected.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        (guard.id.clone(), guard.limiter.clone())
    }

    /// The `Auth` of the slot currently acting as primary.
    fn primary_auth(&self) -> &Arc<Auth> {
        let index = self.primary_index();
        self.pool.get(index).map_or(&self.auth, |slot| &slot.auth)
    }

    /// The primary slot's index, clamped to the pool.
    /// Whether `index` may be parked for a refused login: only while another
    /// key of the pool is still usable. The last usable key is never parked, so
    /// a refusal that is not about the key (an account switch, an IG-wide 403)
    /// costs no more than it did before keys could be parked: the next request
    /// tries it again.
    fn may_park(&self, index: usize) -> bool {
        Self::may_park_in(&self.pool, index)
    }

    /// Parks `index` for a refused login if another key is still usable, as one
    /// step under `park_lock`. Returns whether it parked.
    fn try_park_refused(&self, index: usize) -> bool {
        let _guard = match self.park_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !self.may_park(index) {
            return false;
        }
        if let Some(slot) = self.pool.get(index) {
            slot.mark_refused();
        }
        true
    }

    fn may_park_in(pool: &[KeySlot], index: usize) -> bool {
        pool.iter()
            .enumerate()
            .any(|(i, slot)| i != index && !slot.in_cooldown())
    }

    fn primary_index(&self) -> usize {
        self.primary
            .load(Ordering::Relaxed)
            .min(self.pool.len().saturating_sub(1))
    }

    /// Moves the primary onto `index` when the current one cannot serve.
    ///
    /// The lazy constructors cannot know which key will authenticate — the
    /// first login happens when a request arrives — so the primary is settled
    /// then: the first slot that proves usable takes over if the incumbent is
    /// parked. Without this, `ws_info`, streaming and trading would keep
    /// pointing at a key that failed to log in.
    fn promote_primary_if_needed(&self, index: usize) {
        let current = self.primary_index();
        if current == index {
            return;
        }
        let incumbent_usable = self
            .pool
            .get(current)
            .is_some_and(|slot| !slot.in_cooldown());
        if !incumbent_usable {
            self.primary.store(index, Ordering::Relaxed);
            if let Some(slot) = self.pool.get(index) {
                debug!(
                    key = %redact_key(&slot.api_key),
                    "primary key moved to a key that can authenticate"
                );
            }
        }
    }

    /// Returns the configuration this HTTP client was built with.
    ///
    /// `Config`'s `Debug` / `Display` impls redact credentials and the database
    /// URL, so the returned value can be rendered that way without leaking
    /// secrets. Its `Serialize` impl does **not** redact — never serialize a
    /// `Config` into logs, telemetry or an error payload.
    #[inline]
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }
}

/// Makes an HTTP request with automatic rate limiting and retry on rate limit errors
///
/// This function provides a centralized way to make HTTP requests to the IG Markets API
/// with built-in rate limiting and automatic retry logic.
///
/// # Arguments
///
/// * `client` - The HTTP client to use for the request
/// * `rate_limiter` - Shared rate limiter (borrowed) to pace the request
/// * `method` - HTTP method (GET, POST, PUT, DELETE, etc.)
/// * `url` - Full URL to request
/// * `headers` - Vector of (header_name, header_value) tuples
/// * `body` - Optional request body (will be serialized to JSON)
/// * `retry_config` - Retry configuration (max retries and delay)
///
/// # Returns
///
/// * `Ok(Response)` - Successful HTTP response
/// * `Err(AppError)` - Error if request fails (excluding rate limit errors which are retried)
///
/// Retry is always finite: transient failures (429, 5xx, and IG allowance
/// rate limits) are retried with exponential backoff up to
/// `retry_config.max_retries()`; everything else fails fast. The 401
/// token-refresh path is handled by the caller, not here.
///
/// This low-level helper accepts a caller-owned transport. A zero retry count
/// disables this function's retry loop, but cannot disable redirects or
/// protocol retries configured in that transport. Use
/// [`HttpClient::request_with_policy`] with [`RequestPolicy::SingleAttempt`]
/// for the complete single-attempt contract.
///
/// # Example
///
/// ```ignore
/// use ig_client::application::http::make_http_request;
/// use ig_client::model::retry::RetryConfig;
/// use reqwest::{Client, Method};
///
/// let client = Client::new();
/// let rate_limiter = RateLimiter::new(&config);
/// let headers = vec![
///     ("X-IG-API-KEY", "your-api-key"),
///     ("Content-Type", "application/json"),
/// ];
///
/// // Finite defaults (DEFAULT_MAX_RETRIES retries, exponential backoff)
/// let response = make_http_request(
///     &client,
///     &rate_limiter,
///     Method::GET,
///     "https://demo-api.ig.com/gateway/deal/markets/EPIC",
///     headers.clone(),
///     &None::<()>,
///     RetryConfig::default(),
/// ).await?;
///
/// // Maximum 3 retries with a 5 second base delay
/// let response = make_http_request(
///     &client,
///     &rate_limiter,
///     Method::GET,
///     "https://demo-api.ig.com/gateway/deal/markets/EPIC",
///     headers,
///     &None::<()>,
///     RetryConfig::with_max_retries_and_delay(3, 5),
/// ).await?;
/// ```
pub async fn make_http_request<B: Serialize>(
    client: &Client,
    rate_limiter: &RateLimiter,
    method: Method,
    url: &str,
    headers: Vec<(&str, &str)>,
    body: &Option<B>,
    retry_config: RetryConfig,
) -> Result<Response, AppError> {
    make_http_request_paced(
        client,
        Pacing::key_only(rate_limiter),
        method,
        url,
        headers,
        body,
        retry_config,
        false,
    )
    .await
}

/// Same as [`make_http_request`], but paced against a key budget *and* the
/// account budget its keys share.
///
/// # Errors
/// Same as [`make_http_request`].
#[allow(clippy::too_many_arguments)]
pub async fn make_http_request_with_account<B: Serialize>(
    client: &Client,
    pacing: Pacing<'_>,
    method: Method,
    url: &str,
    headers: Vec<(&str, &str)>,
    body: &Option<B>,
    retry_config: RetryConfig,
) -> Result<Response, AppError> {
    make_http_request_paced(
        client,
        pacing,
        method,
        url,
        headers,
        body,
        retry_config,
        false,
    )
    .await
}

/// Same as [`make_http_request`], but told whether the first send already owns
/// a token.
///
/// `reserved = true` means the caller took a cell from `rate_limiter` for this
/// request and the first attempt must not take another. Retries always pace
/// themselves: each one is a fresh request as far as IG is concerned.
#[allow(clippy::too_many_arguments)]
pub async fn make_http_request_reserved<B: Serialize>(
    client: &Client,
    rate_limiter: &RateLimiter,
    method: Method,
    url: &str,
    headers: Vec<(&str, &str)>,
    body: &Option<B>,
    retry_config: RetryConfig,
    reserved: bool,
) -> Result<Response, AppError> {
    make_http_request_paced(
        client,
        Pacing::key_only(rate_limiter),
        method,
        url,
        headers,
        body,
        retry_config,
        reserved,
    )
    .await
}

/// The one place a request is actually sent, and so the one place both budgets
/// are charged.
///
/// `reserved = true` means the caller already holds this key's token for the
/// first send. The account budget is never pre-reserved: it is taken here,
/// immediately before each send, so logins, refreshes and every retry pay it
/// too.
///
/// # Errors
/// Same as [`make_http_request`].
#[allow(clippy::too_many_arguments)]
pub async fn make_http_request_paced<B: Serialize>(
    client: &Client,
    pacing: Pacing<'_>,
    method: Method,
    url: &str,
    headers: Vec<(&str, &str)>,
    body: &Option<B>,
    retry_config: RetryConfig,
    reserved: bool,
) -> Result<Response, AppError> {
    send_paced(
        client,
        pacing,
        method,
        url,
        headers,
        body,
        retry_config,
        reserved,
        None,
    )
    .await
}

/// [`make_http_request_paced`], which also keeps in `refusals` what a refused request was told.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_paced<B: Serialize>(
    client: &Client,
    pacing: Pacing<'_>,
    method: Method,
    url: &str,
    headers: Vec<(&str, &str)>,
    body: &Option<B>,
    retry_config: RetryConfig,
    reserved: bool,
    refusals: Option<&Refusals>,
) -> Result<Response, AppError> {
    let rate_limiter = pacing.key;
    let max_retries = retry_config.max_retries();

    // Pace this request against the bucket for its endpoint class (trading /
    // historical / non-trading) so trading calls never queue behind bulk
    // non-trading traffic. The class is derived purely from the method + URL.
    let class = classify_endpoint(&method, url);

    // Bounded loop: `attempt` ranges over [0, max_retries]. Attempt 0 is the
    // first try; each further attempt is a retry. This can never loop forever.
    for attempt in 0..=max_retries {
        // Pace this request against its class bucket before sending, unless the
        // caller already reserved the token for this first send. Reserving and
        // then waiting again would spend two cells on one request and halve the
        // effective rate. Every retry is a *new* request to IG and pays its own
        // token; the limiter is shared by reference and each governor bucket is
        // internally `Arc`-backed, so no lock guard is held across this await.
        if attempt > 0 || !reserved {
            rate_limiter.wait_for(class).await;
        }

        // Last gate before the wire: the account budget is charged per physical
        // request, so a retry costs another token just as a first send does.
        pacing.charge_account(class).await;

        debug!(%method, %url, class = ?class, "http request");

        // Build request
        let mut request = client.request(method.clone(), url);

        // Add headers
        for (name, value) in &headers {
            request = request.header(*name, *value);
        }

        // Add body if present
        if let Some(b) = body {
            request = request.json(b);
        }

        // Send request
        let response = request.send().await?;
        let status = response.status();
        debug!(status = ?status, "http response");

        if status.is_success() {
            return Ok(response);
        }

        // Classify the failure into a retryable error or an immediate return.
        // Body-dependent statuses (401, 403) are handled inline; everything
        // else goes through the pure `classify_status` helper.
        let retryable_err: AppError = match status {
            StatusCode::FORBIDDEN => {
                let body_text = start_of_body(response, DECIDING_BODY_WAIT, usize::MAX).await;

                // Historical data allowance is a weekly quota (default 10,000 data points).
                // Retrying is pointless — fail fast and let the caller decide.
                if body_text.contains("exceeded-account-historical-data-allowance") {
                    error!("historical data allowance exceeded (weekly quota exhausted)");
                    return Err(AppError::HistoricalDataAllowanceExceeded {
                        allowance_expiry: 0,
                    });
                }

                // Which allowance ran out decides what the caller may do about
                // it, so each one gets its own error instead of collapsing into
                // a single "rate limited".
                if body_text.contains("exceeded-api-key-allowance") {
                    // Fail fast rather than spending ~76 s of backoff on a key
                    // that has just said it is empty. With a pool the caller
                    // rotates immediately - including on `/session`, where the
                    // backoff used to be paid before any rotation could happen -
                    // and with a single key the caller learns sooner.
                    warn!("api key allowance exceeded");
                    return Err(AppError::ApiKeyAllowanceExceeded);
                } else if body_text.contains("exceeded-account-trading-allowance") {
                    warn!("account trading allowance exceeded");
                    return Err(AppError::TradingAllowanceExceeded);
                } else if body_text.contains("exceeded-account-allowance") {
                    // Every key of a pool authenticates this same account, so
                    // retrying here only spends more of an allowance that is
                    // already gone. Fail fast and let the caller back off.
                    warn!("account allowance exceeded");
                    return Err(AppError::AccountAllowanceExceeded);
                } else {
                    let error_code = ig_error_code(&body_text);
                    error!(
                        status = ?status,
                        error_code = error_code.as_deref().unwrap_or("-"),
                        "forbidden"
                    );
                    if let Some(refusals) = refusals {
                        refusals.record_body(status, &body_text);
                    }
                    return Err(AppError::Unexpected(status));
                }
            }
            StatusCode::UNAUTHORIZED => {
                let body_text = start_of_body(response, DECIDING_BODY_WAIT, usize::MAX).await;
                if body_text.contains("oauth-token-invalid") {
                    // Surface to the caller so it can refresh the token and replay.
                    return Err(AppError::OAuthTokenExpired);
                }
                let error_code = ig_error_code(&body_text);
                error!(
                    status = ?status,
                    error_code = error_code.as_deref().unwrap_or("-"),
                    "unauthorized"
                );
                if let Some(refusals) = refusals {
                    refusals.unauthorized.record(error_code);
                }
                return Err(AppError::Unauthorized);
            }
            other => match classify_status(other) {
                StatusClass::Retryable => {
                    // Drain the body (without logging it) so reqwest can return
                    // the connection to the pool; an undrained body forces the
                    // connection closed and amplifies load during retry storms.
                    let _ = response.bytes().await;
                    if other == StatusCode::TOO_MANY_REQUESTS {
                        // No body to say which budget ran out, so this stays
                        // generic: reading it as a per-key rejection would burn
                        // keys for an account-wide limit.
                        warn!(status = ?other, "rate limit (429) hit");
                        AppError::RateLimitExceeded
                    } else {
                        warn!(status = ?other, "server error");
                        AppError::Unexpected(other)
                    }
                }
                StatusClass::Permanent if other.is_client_error() => {
                    // A character takes at most four bytes.
                    let body =
                        start_of_body(response, REFUSED_BODY_WAIT, REFUSED_BODY_MAX * 4).await;
                    error!(
                        status = ?other,
                        error_code = ig_error_code(&body).as_deref().unwrap_or("-"),
                        "request failed"
                    );
                    if let Some(refusals) = refusals {
                        refusals.record_body(other, &body);
                    }
                    return Err(AppError::Unexpected(other));
                }
                StatusClass::Permanent => {
                    error!(status = ?other, "request failed");
                    return Err(AppError::Unexpected(other));
                }
            },
        };

        // We have a transient failure. Retry with exponential backoff unless the
        // budget is exhausted (`attempt` here is < max_retries only when retrying).
        if attempt < max_retries {
            let delay = retry_config.delay_for_attempt(attempt);
            let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
            warn!(
                attempt = attempt.saturating_add(1),
                max_retries, delay_ms, "retrying after transient failure"
            );
            tokio::time::sleep(delay).await;
            continue;
        }

        error!(max_retries, "retries exhausted after transient failures");
        return Err(retryable_err);
    }

    // Unreachable: `0..=max_retries` always yields at least one iteration and the
    // final iteration returns. Kept to satisfy the type checker without a panic.
    Err(AppError::RateLimitExceeded)
}

/// Maximum number of characters of a response body echoed into a
/// deserialization error message.
///
/// Long enough to spot the offending field against the real IG payload, short
/// enough to keep error messages and logs bounded.
const BODY_SNIPPET_MAX_CHARS: usize = 500;

/// Returns whether `path` targets the auth-adjacent `/session` endpoint, whose
/// response body can carry credentials / session tokens and must never be
/// echoed into an error message.
#[must_use]
#[inline]
fn is_auth_endpoint(path: &str) -> bool {
    path.contains("/session")
}

/// Truncates a response body to at most [`BODY_SNIPPET_MAX_CHARS`] characters
/// for inclusion in an error message.
///
/// Truncation is on `char` boundaries so it never splits a UTF-8 code point;
/// a truncation marker is appended when the body was longer than the limit.
#[must_use]
#[inline]
fn truncate_body_snippet(body: &str) -> String {
    let truncated = match body.char_indices().nth(BODY_SNIPPET_MAX_CHARS) {
        // `idx` is the byte offset of the (limit+1)-th char, so `..idx` keeps
        // exactly `BODY_SNIPPET_MAX_CHARS` chars on a valid boundary.
        Some((idx, _)) => format!("{}... (truncated)", &body[..idx]),
        None => body.to_string(),
    };
    // Keep the snippet on one line: the error string is logged, so raw
    // newlines / control characters would fragment the log record and allow
    // log-injection-style confusion. Escape CR/LF/TAB to their literal forms.
    truncated
        .replace('\\', "\\\\")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

/// Classification of an HTTP status code for retry decisions.
///
/// Body-dependent statuses (401, 403) are handled separately in
/// [`make_http_request`]; this covers the status-only decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusClass {
    /// Transient failure: retry with backoff.
    Retryable,
    /// Permanent failure: return immediately.
    Permanent,
}

/// Classifies a non-success HTTP status as transient (retryable) or permanent.
///
/// Transient: `429 Too Many Requests` and any `5xx` server error. Everything
/// else (client errors other than 429) is permanent and fails fast.
#[must_use]
#[inline]
pub(crate) fn classify_status(status: StatusCode) -> StatusClass {
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        StatusClass::Retryable
    } else {
        StatusClass::Permanent
    }
}

/// Classifies an IG endpoint into its `RateLimitClass` from the HTTP method
/// and request path (or full URL).
///
/// Mapping:
/// - `POST` / `PUT` / `DELETE` on `positions/otc` or `workingorders/otc`
///   (order and position mutations, including position close via
///   `POST` + `_method: DELETE`) → `RateLimitClass::Trading`.
/// - Any path under `prices/` (historical price fetches) →
///   `RateLimitClass::Historical`.
/// - Everything else (market data, account queries, sentiment, watchlists,
///   working-order / position *reads*, …) → `RateLimitClass::NonTrading`.
///
/// `path` may be a bare path or a full URL; matching is by path substring, so
/// both `positions/otc` and `.../positions/otc/{deal_id}` classify as trading.
/// Full URLs are normalized before matching; hosts, queries and fragments are
/// excluded. The selector and the physical-send pacing use the same classifier.
/// A `GET` on `positions` or `workingorders` is a read and stays non-trading.
#[must_use]
#[inline]
pub(crate) fn classify_endpoint(method: &Method, path: &str) -> RateLimitClass {
    let parsed = reqwest::Url::parse(path).ok();
    let path = parsed.as_ref().map_or_else(
        || path.split(['?', '#']).next().unwrap_or(path),
        reqwest::Url::path,
    );
    let is_mutation = matches!(*method, Method::POST | Method::PUT | Method::DELETE);
    let is_trading_path = path.contains("positions/otc") || path.contains("workingorders/otc");

    if is_mutation && is_trading_path {
        RateLimitClass::Trading
    } else if path.contains("prices/") {
        RateLimitClass::Historical
    } else {
        RateLimitClass::NonTrading
    }
}

#[cfg(test)]
#[path = "http_policy_tests.rs"]
mod single_attempt_tests;

#[cfg(test)]
mod tests {
    use super::{
        Arc, Auth, Config, Duration, Instant, KeySlot, RateLimiter, StatusClass, StdMutex,
        classify_endpoint, classify_status, redact_key,
    };
    use crate::application::config::Credentials;
    use crate::application::rate_limiter::RateLimitClass;
    use reqwest::{Method, StatusCode};

    const BASE: &str = "https://demo-api.ig.com/gateway/deal";

    /// Sends one request to a server that answers `status` with the start of a body that
    /// never ends. Returns the error, what was kept and how long it took on the paused clock.
    async fn refused_with_an_endless_body(
        status: &str,
        start: &str,
    ) -> (crate::error::AppError, super::Refusals, Duration) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("its address");
        let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 1000\r\n\r\n{start}");
        // An unbounded read must fail the test, not hang it: the server hangs up after 20 s
        // of real time. The paused clock would skip a tokio timer here.
        let (hang_up, hung_up) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            drop(hang_up);
        });
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("one request");
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await;
            socket
                .write_all(answer.as_bytes())
                .await
                .expect("the start of the answer");
            let _ = hung_up.await;
        });
        let refusals = super::Refusals::default();
        let began = tokio::time::Instant::now();
        let error = super::send_paced(
            &reqwest::Client::new(),
            super::Pacing {
                key: &RateLimiter::new(&crate::application::config::RateLimiterConfig {
                    max_requests: 60,
                    period_seconds: 60,
                    burst_size: 10,
                }),
                account: None,
            },
            Method::GET,
            &format!("http://{address}/accounts"),
            Vec::new(),
            &None::<()>,
            crate::model::retry::RetryConfig::default(),
            false,
            Some(&refusals),
        )
        .await
        .expect_err("the request is refused");
        let took = began.elapsed();
        server.abort();
        (error, refusals, took)
    }

    /// A body that never ends does not hold the request: what arrived is kept.
    #[tokio::test(start_paused = true)]
    async fn test_a_refused_request_does_not_wait_for_a_body_that_never_ends() {
        let (error, refusals, took) =
            refused_with_an_endless_body("400 Bad Request", "start").await;
        assert!(matches!(
            error,
            crate::error::AppError::Unexpected(StatusCode::BAD_REQUEST)
        ));
        assert_eq!(
            refusals.refused.get().map(|(_, refused)| refused),
            Some((StatusCode::BAD_REQUEST, "start".to_owned()))
        );
        assert!(took >= super::REFUSED_BODY_WAIT && took < super::DECIDING_BODY_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_403_whose_body_never_ends_keeps_its_start() {
        let (error, refusals, took) = refused_with_an_endless_body("403 Forbidden", "start").await;
        assert!(matches!(
            error,
            crate::error::AppError::Unexpected(StatusCode::FORBIDDEN)
        ));
        assert_eq!(
            refusals.forbidden.get().and_then(|(_, body)| body),
            Some("start".to_owned())
        );
        assert_eq!(
            refusals.refused.get().map(|(_, refused)| refused),
            Some((StatusCode::FORBIDDEN, "start".to_owned()))
        );
        assert!(took >= super::DECIDING_BODY_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_403_whose_body_never_ends_still_names_its_allowance() {
        use crate::error::AppError;
        type IsExpected = fn(&AppError) -> bool;
        let cases: [(&str, IsExpected); 4] = [
            ("exceeded-account-historical-data-allowance", |error| {
                matches!(error, AppError::HistoricalDataAllowanceExceeded { .. })
            }),
            ("exceeded-api-key-allowance", |error| {
                matches!(error, AppError::ApiKeyAllowanceExceeded)
            }),
            ("exceeded-account-trading-allowance", |error| {
                matches!(error, AppError::TradingAllowanceExceeded)
            }),
            ("exceeded-account-allowance", |error| {
                matches!(error, AppError::AccountAllowanceExceeded)
            }),
        ];
        for (code, is_expected) in cases {
            let start = format!(r#"{{"errorCode":"error.public-api.{code}""#);
            let (error, refusals, _) = refused_with_an_endless_body("403 Forbidden", &start).await;
            assert!(is_expected(&error), "{code}: {error:?}");
            assert!(refusals.forbidden.get().is_none(), "{code}");
            assert!(refusals.refused.get().is_none(), "{code}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_401_whose_body_never_ends_is_still_classified() {
        use crate::error::AppError;
        let (error, refusals, took) =
            refused_with_an_endless_body("401 Unauthorized", "start").await;
        assert!(matches!(error, AppError::Unauthorized));
        assert_eq!(
            refusals.unauthorized.get().map(|(_, code)| code),
            Some(None)
        );
        assert!(took >= super::DECIDING_BODY_WAIT);

        let start = r#"{"errorCode":"error.security.oauth-token-invalid""#;
        let (error, refusals, _) = refused_with_an_endless_body("401 Unauthorized", start).await;
        assert!(matches!(error, AppError::OAuthTokenExpired));
        assert!(refusals.unauthorized.get().is_none());
    }

    #[test]
    fn test_ig_error_code_reads_the_code_and_nothing_else() {
        use super::ig_error_code;
        assert_eq!(
            ig_error_code(r#"{"errorCode":"error.security.api-key-disabled"}"#).as_deref(),
            Some("error.security.api-key-disabled")
        );
        assert_eq!(ig_error_code("not json"), None);
        assert_eq!(ig_error_code(r#"{"other":"x"}"#), None);
        // Anything that does not look like an IG code is not echoed into a log.
        assert_eq!(
            ig_error_code(r#"{"errorCode":"secret value with spaces"}"#),
            None
        );
    }

    #[test]
    fn test_only_a_plain_403_counts_as_a_key_refusal() {
        use super::is_key_refusal;
        use crate::error::AppError;
        assert!(is_key_refusal(&AppError::Unexpected(StatusCode::FORBIDDEN)));
        assert!(!is_key_refusal(&AppError::ApiKeyAllowanceExceeded));
        assert!(!is_key_refusal(&AppError::Unexpected(
            StatusCode::BAD_GATEWAY
        )));
    }

    #[test]
    fn test_classify_endpoint_post_positions_otc_is_trading() {
        assert_eq!(
            classify_endpoint(&Method::POST, &format!("{BASE}/positions/otc")),
            RateLimitClass::Trading
        );
    }

    #[test]
    fn test_classify_endpoint_get_prices_is_historical() {
        assert_eq!(
            classify_endpoint(&Method::GET, &format!("{BASE}/prices/CS.D.EURUSD.MINI.IP")),
            RateLimitClass::Historical
        );
    }

    #[test]
    fn test_classify_endpoint_get_markets_is_non_trading() {
        assert_eq!(
            classify_endpoint(&Method::GET, &format!("{BASE}/markets/CS.D.EURUSD.MINI.IP")),
            RateLimitClass::NonTrading
        );
    }

    #[test]
    fn test_classify_endpoint_put_position_update_is_trading() {
        // Position amend: PUT positions/otc/{deal_id}.
        assert_eq!(
            classify_endpoint(&Method::PUT, &format!("{BASE}/positions/otc/DIAAAABBBCCC")),
            RateLimitClass::Trading
        );
    }

    #[test]
    fn test_classify_endpoint_delete_working_order_is_trading() {
        assert_eq!(
            classify_endpoint(
                &Method::DELETE,
                &format!("{BASE}/workingorders/otc/DIAAAABBBCCC")
            ),
            RateLimitClass::Trading
        );
    }

    #[test]
    fn test_classify_endpoint_get_positions_read_is_non_trading() {
        // A GET on positions is a read, not a mutation, so it stays non-trading.
        assert_eq!(
            classify_endpoint(&Method::GET, &format!("{BASE}/positions")),
            RateLimitClass::NonTrading
        );
    }

    #[test]
    fn test_classify_status_429_is_retryable() {
        assert_eq!(
            classify_status(StatusCode::TOO_MANY_REQUESTS),
            StatusClass::Retryable
        );
    }

    #[test]
    fn test_classify_status_500_is_retryable() {
        assert_eq!(
            classify_status(StatusCode::INTERNAL_SERVER_ERROR),
            StatusClass::Retryable
        );
        assert_eq!(
            classify_status(StatusCode::BAD_GATEWAY),
            StatusClass::Retryable
        );
        assert_eq!(
            classify_status(StatusCode::SERVICE_UNAVAILABLE),
            StatusClass::Retryable
        );
    }

    #[test]
    fn test_classify_status_400_is_permanent() {
        assert_eq!(
            classify_status(StatusCode::BAD_REQUEST),
            StatusClass::Permanent
        );
        assert_eq!(
            classify_status(StatusCode::NOT_FOUND),
            StatusClass::Permanent
        );
        assert_eq!(
            classify_status(StatusCode::CONFLICT),
            StatusClass::Permanent
        );
    }

    #[test]
    fn test_truncate_body_snippet_short_body_is_unchanged() {
        let body = r#"{"errorCode":"validation.null-not-allowed.request.epic"}"#;
        assert_eq!(super::truncate_body_snippet(body), body);
    }

    #[test]
    fn test_truncate_body_snippet_long_body_is_truncated_on_char_boundary() {
        // A multi-byte char repeated past the limit must not be split.
        let body = "é".repeat(super::BODY_SNIPPET_MAX_CHARS + 50);
        let snippet = super::truncate_body_snippet(&body);
        assert!(snippet.ends_with("... (truncated)"));
        // The kept prefix is exactly the char limit (each `é` is 2 bytes).
        let kept = snippet.trim_end_matches("... (truncated)");
        assert_eq!(kept.chars().count(), super::BODY_SNIPPET_MAX_CHARS);
    }

    #[test]
    fn test_is_auth_endpoint_matches_session_paths_only() {
        assert!(super::is_auth_endpoint("/gateway/deal/session"));
        assert!(super::is_auth_endpoint("/session"));
        assert!(!super::is_auth_endpoint(
            "/gateway/deal/markets/CS.D.EURUSD.MINI.IP"
        ));
    }

    /// A DTO with a required field, used to force a deserialization failure
    /// against an unexpected IG payload shape.
    #[derive(Debug, serde::Deserialize)]
    struct RequiredFieldDto {
        #[allow(dead_code)]
        instrument_type: String,
    }

    #[tokio::test]
    async fn test_parse_response_malformed_body_includes_status_and_snippet() {
        use super::HttpClient;
        use crate::error::AppError;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // A 200 whose body does not match the target DTO (DTO drift).
        Mock::given(method("GET"))
            .and(path("/markets/CS.D.EURUSD.MINI.IP"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"unexpectedField":"surprise","another":"drifted"}"#,
                "application/json",
            ))
            .mount(&server)
            .await;

        let url = format!("{}/markets/CS.D.EURUSD.MINI.IP", server.uri());
        let response = reqwest::Client::new()
            .get(&url)
            .send()
            .await
            .expect("request should reach the mock server");

        let client = HttpClient::new_lazy(crate::application::config::Config::default())
            .expect("lazy HTTP client construction should succeed");
        let result: Result<RequiredFieldDto, AppError> = client.parse_response(response).await;

        let msg = match result {
            Err(AppError::Deserialization(msg)) => msg,
            other => panic!("expected AppError::Deserialization, got {other:?}"),
        };
        // Status, endpoint, and a body snippet all present.
        assert!(
            msg.contains("200"),
            "error should carry the HTTP status: {msg}"
        );
        assert!(
            msg.contains("/markets/"),
            "error should carry the endpoint URL: {msg}"
        );
        assert!(
            msg.contains("body:"),
            "error should carry a body snippet: {msg}"
        );
        assert!(
            msg.contains("unexpectedField"),
            "error should include the malformed body snippet: {msg}"
        );
    }

    #[tokio::test]
    async fn test_parse_response_session_endpoint_omits_body_snippet() {
        use super::HttpClient;
        use crate::error::AppError;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A /session body that fails to deserialize into the target DTO but
        // carries a token-shaped secret. The error must NOT echo the body.
        const SECRET: &str = "SUPER-SECRET-OAUTH-TOKEN-VALUE";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/session"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!(r#"{{"oauthToken":{{"access_token":"{SECRET}"}}}}"#),
                "application/json",
            ))
            .mount(&server)
            .await;

        let url = format!("{}/session", server.uri());
        let response = reqwest::Client::new()
            .post(&url)
            .send()
            .await
            .expect("request should reach the mock server");

        let client = HttpClient::new_lazy(crate::application::config::Config::default())
            .expect("lazy HTTP client construction should succeed");
        let result: Result<RequiredFieldDto, AppError> = client.parse_response(response).await;

        let msg = match result {
            Err(AppError::Deserialization(msg)) => msg,
            other => panic!("expected AppError::Deserialization, got {other:?}"),
        };
        // Status and endpoint are present for diagnosis...
        assert!(
            msg.contains("200"),
            "error should carry the HTTP status: {msg}"
        );
        assert!(
            msg.contains("/session"),
            "error should carry the endpoint URL: {msg}"
        );
        // ...but the auth-adjacent body (and any token in it) is NOT echoed.
        assert!(
            !msg.contains("body:"),
            "session errors must not include a body snippet: {msg}"
        );
        assert!(
            !msg.contains(SECRET),
            "session errors must never leak token material: {msg}"
        );
    }

    #[test]
    fn test_redact_key_shows_only_a_prefix() {
        let key = "fixture-key-for-redaction-only";
        let shown = redact_key(key);
        assert_eq!(shown, "fixture-…");
        assert!(
            !shown.contains("key-for-redaction-only"),
            "the secret suffix must not be displayed"
        );
    }

    #[test]
    fn test_redact_key_handles_short_and_empty_keys() {
        assert_eq!(redact_key("abc"), "abc…");
        assert_eq!(redact_key(""), "…");
    }

    fn slot(api_key: &str) -> KeySlot {
        let config = Arc::new(Config::from_credentials(Credentials::new(
            "user".into(),
            "pass".into(),
            "ACC".into(),
            api_key.into(),
        )));
        KeySlot {
            api_key: api_key.to_string(),
            rate_limiter: RateLimiter::new(&config.rate_limiter),
            auth: Arc::new(Auth::try_new(config).expect("auth builds in tests")),
            cooldown_until: Arc::new(StdMutex::new(None)),
        }
    }

    #[test]
    fn test_key_slot_cooldown_marks_and_expires() {
        let s = slot("key-a");
        assert!(!s.in_cooldown(), "a fresh slot is available");

        s.mark_exhausted();
        assert!(s.in_cooldown(), "a rejected key is skipped");

        // Simulate the cooldown having elapsed.
        *s.cooldown_until.lock().expect("lock") = Some(Instant::now() - Duration::from_secs(1));
        assert!(
            !s.in_cooldown(),
            "the key returns to the pool once it refills"
        );
    }

    fn high_burst_test_client(
        base_url: &str,
        api_key: &str,
        account_id: &str,
    ) -> Arc<super::HttpClient> {
        let mut cfg = Config::from_credentials(Credentials::new(
            "user".into(),
            "pass".into(),
            account_id.into(),
            api_key.into(),
        ));
        cfg.rest_api.base_url = base_url.to_string();
        cfg.api_version = Some(2);
        cfg.rate_limiter = super::RateLimiterConfig {
            max_requests: 500,
            period_seconds: 1,
            burst_size: 500,
        };
        let account_limiter = RateLimiter::new(&cfg.rate_limiter);
        Arc::new(
            super::HttpClient::new_lazy_with_test_account_limiter(cfg, account_limiter)
                .expect("test client builds"),
        )
    }

    fn v2_session_json(account_id: &str) -> serde_json::Value {
        serde_json::json!({
            "accountType": "CFD",
            "accountInfo": {
                "balance": 0.0,
                "deposit": 0.0,
                "profitLoss": 0.0,
                "available": 0.0
            },
            "currencyIsoCode": "EUR",
            "currencySymbol": "€",
            "currentAccountId": account_id,
            "lightstreamerEndpoint": "https://ls.example.invalid",
            "accounts": [
                {"accountId": account_id, "accountName": "Test", "preferred": true, "accountType": "CFD"}
            ],
            "clientId": "CLIENT",
            "timezoneOffset": 0,
            "hasActiveDemoAccounts": true,
            "hasActiveLiveAccounts": false,
            "trailingStopsEnabled": false,
            "reroutingEnvironment": null,
            "dealingEnabled": true
        })
    }

    /// Regression for #127: simultaneous 401 responses followed by a failed
    /// login share the single failed login (preserving the typed error variant)
    /// across all queued callers, while allowing a later independent retry.
    #[tokio::test]
    async fn test_concurrent_401_failed_login_shares_typed_error_and_allows_retry() {
        use super::AppError;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        #[derive(Debug, serde::Deserialize)]
        struct OkBody {
            #[allow(dead_code)]
            ok: bool,
        }

        const ACC: &str = "ACC-FAIL-SHARE-UNIT";
        let server = MockServer::start().await;
        let login_count = Arc::new(AtomicUsize::new(0));

        struct FlakyLogin {
            count: Arc<AtomicUsize>,
        }
        impl wiremock::Respond for FlakyLogin {
            fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
                let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 2 {
                    return ResponseTemplate::new(401)
                        .set_delay(Duration::from_millis(400))
                        .set_body_json(serde_json::json!({
                            "errorCode": "error.security.invalid-details"
                        }));
                }
                ResponseTemplate::new(200)
                    .insert_header("CST", format!("CST-{n}"))
                    .insert_header("X-SECURITY-TOKEN", format!("XST-{n}"))
                    .set_body_json(v2_session_json(ACC))
            }
        }

        Mock::given(method("POST"))
            .and(path("/session"))
            .respond_with(FlakyLogin {
                count: Arc::clone(&login_count),
            })
            .mount(&server)
            .await;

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
            .and(header("X-SECURITY-TOKEN", "XST-3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&server)
            .await;

        let client = high_burst_test_client(&server.uri(), "key-fail-share", ACC);

        // Login #1 -> XST-1.
        let sess = client.get_session().await.expect("initial login");
        assert_eq!(sess.x_security_token.as_deref(), Some("XST-1"));
        assert_eq!(login_count.load(Ordering::SeqCst), 1);

        // 5 concurrent 401s hit login #2 (delayed 400ms, returns 401).
        let mut handles = Vec::new();
        for _ in 0..5 {
            let c = Arc::clone(&client);
            handles.push(tokio::spawn(async move {
                c.get::<OkBody>("/positions", Some(2)).await
            }));
        }
        for h in handles {
            let res = h.await.expect("task joined");
            assert!(
                matches!(res, Err(AppError::Unauthorized)),
                "every waiter must observe AppError::Unauthorized, got {res:?}"
            );
        }
        assert_eq!(
            login_count.load(Ordering::SeqCst),
            2,
            "all 5 concurrent 401s must share a single failed login"
        );

        // Later independent call retries cleanly (login #3 -> XST-3).
        let later = client.get::<OkBody>("/positions", Some(2)).await;
        assert!(later.is_ok(), "independent retry should succeed: {later:?}");
        assert_eq!(login_count.load(Ordering::SeqCst), 3);
    }

    /// Regression for #127: overlapping failed generations do not clobber each
    /// other's single-flight entry, and a truncated login response preserves a
    /// transport error category (`Network` or `Io`) for both leader and waiters.
    #[tokio::test]
    async fn test_truncated_login_preserves_transport_error_and_per_gen_isolation() {
        use super::AppError;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let server_connections = Arc::clone(&connections);

        // Keep accepting connections and count them so an extra login from a
        // clobbered flight would be observed rather than masked by a closed socket.
        let server_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                server_connections.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nCST: C1\r\nX-SECURITY-TOKEN: X1\r\nContent-Length: 500\r\n\r\n{\"acc",
                        )
                        .await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let client = high_burst_test_client(&format!("http://{addr}"), "key-trunc", "ACC-TRUNC");
        let auth = Arc::clone(client.primary_auth());

        // Spawn two callers for generation 2 and one delayed caller for generation 1
        // concurrently: generation 1 must not clobber generation 2's flight, and
        // both leader and waiter must keep the same transient retry classification.
        let a1 = Arc::clone(&auth);
        let a2 = Arc::clone(&auth);
        let a_old = Arc::clone(&auth);
        let h1 = tokio::spawn(async move { a1.force_refresh_if_unchanged(2).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let h_old = tokio::spawn(async move { a_old.force_refresh_if_unchanged(1).await });
        let h2 = tokio::spawn(async move { a2.force_refresh_if_unchanged(2).await });

        let r1 = h1.await.expect("h1 joined");
        let r2 = h2.await.expect("h2 joined");
        let r_old = h_old.await.expect("h_old joined");

        for (label, res) in [
            ("leader-gen2", r1),
            ("waiter-gen2", r2),
            ("delayed-gen1", r_old),
        ] {
            let err = res.expect_err("truncated login must fail");
            assert!(
                matches!(err, AppError::Network(_) | AppError::Io(_)),
                "{label} must preserve transport error category, got {err:?}"
            );
            assert!(
                crate::application::client::is_transient_confirmation_error(&err),
                "{label} must preserve transient retry classification, got {err:?}"
            );
        }

        assert_eq!(
            connections.load(Ordering::SeqCst),
            2,
            "expected exactly two login attempts, one per generation"
        );

        server_task.abort();
        let _ = server_task.await;
    }
}
