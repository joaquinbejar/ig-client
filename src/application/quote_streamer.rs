/******************************************************************************
   Author: Joaquín Béjar García
   Email: jb@taunais.com
   Date: 23/10/26
******************************************************************************/
//! Live quotes for a rotating set of instruments, within IG's streaming cap.
//!
//! IG caps how many instruments one account can stream at once (about
//! thirty), so a service that prices whichever option it is about to trade
//! cannot subscribe to everything it might need. [`QuoteStreamer`] subscribes
//! on demand: the first request for an EPIC opens a `MERGE` subscription to
//! its `PRICE:{account}:{epic}` item on the `Pricing` data adapter, whose
//! snapshot is the current quote, and later requests read the latest update
//! without asking IG anything.
//!
//! The pricing item rather than `MARKET:{epic}`: on 2026-10-23 IG's demo
//! servers refused every `MARKET:` group with "invalid group" (code 21),
//! options and indices alike, while the pricing item of the same option
//! answered with its snapshot at once. When the cap is
//! reached, the instrument used least recently is unsubscribed to make room.
//!
//! Unlike [`DynamicMarketStreamer`](crate::application::dynamic_streamer::DynamicMarketStreamer),
//! which re-subscribes its whole list on every change, adding or dropping one
//! instrument here is one control request on the open session: the other
//! subscriptions keep flowing.
//!
//! A streamed quote does not count against the REST API allowance, which is
//! the point: a quote read through `GET /markets/{epic}` costs one request
//! from a budget the whole application shares.

use crate::application::client::Client;
use crate::application::streaming_convert::StreamingUpdate;
use crate::error::AppError;
use crate::model::streaming::{StreamingPriceField, get_streaming_price_fields};
use crate::presentation::price::PriceData;
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt};
use lightstreamer_rs::{
    Client as LsClient, ClientConfig, Continuity, Credentials, FieldSchema, ItemGroup,
    ServerAddress, SessionEvent, Snapshot, Subscription, SubscriptionEvent, SubscriptionMode,
};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

/// IG's documented cap on the instruments one account streams at once.
pub const DEFAULT_QUOTE_CAPACITY: usize = 30;

/// The latest quote of one instrument, as the stream delivered it.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamQuote {
    /// The instrument.
    pub epic: String,
    /// Best bid, when IG quotes one.
    pub bid: Option<f64>,
    /// Best offer, when IG quotes one.
    pub offer: Option<f64>,
    /// IG's dealing flag (`DEAL`, `CLOSED`, `CALL`, `EDIT`…).
    pub dealing_flag: Option<String>,
    /// IG's own time of the last update, in epoch milliseconds.
    pub timestamp: Option<i64>,
    /// When this process received the update.
    pub received_at: DateTime<Utc>,
}

/// Maximum time [`QuoteStreamer::close`] waits for each spawned task to exit
/// before aborting it and closing the Lightstreamer session.
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time an unactivated subscription entry may remain pending before
/// [`QuoteStreamer`] retires and replaces it.
const DEFAULT_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum consecutive unactivated subscription recoveries per EPIC within a
/// single streaming session before entering cooldown.
const MAX_UNACTIVATED_RECOVERIES: u32 = 3;

/// Pause after exhausting [`MAX_UNACTIVATED_RECOVERIES`] before allowing a
/// fresh subscription attempt for that EPIC on the same session.
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(60);

impl StreamQuote {
    /// Builds a [`StreamQuote`] from a complete MERGE `PriceData` snapshot
    /// (`StreamingUpdate.fields`). Unlike [`Self::merged`], explicit `None`
    /// values from the server clear the corresponding field rather than
    /// retaining stale prices from a previous tick.
    #[must_use]
    pub fn from_price_data(epic: &str, update: &PriceData) -> Self {
        let fields = &update.fields;
        let flag = fields.dealing_flag.as_ref().and_then(|flag| {
            serde_json::to_value(flag)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
        });
        Self {
            epic: epic.to_string(),
            bid: fields.bid_price1,
            offer: fields.ask_price1,
            dealing_flag: flag,
            timestamp: fields.timestamp,
            received_at: Utc::now(),
        }
    }

    /// Applies a fallible [`StreamingUpdate`] conversion to produce the next
    /// [`StreamQuote`], returning `Err` on malformed ticks so callers do not
    /// publish stale prices or advance `received_at`.
    ///
    /// # Errors
    /// Returns [`AppError::Deserialization`] when the Lightstreamer payload
    /// cannot be decoded into [`PriceData`].
    pub(crate) fn try_from_streaming_update(
        epic: &str,
        update: &StreamingUpdate,
    ) -> Result<Self, AppError> {
        let data = PriceData::from_fields(
            update.item_name.as_deref(),
            update.item_pos,
            update.is_snapshot,
            &update.fields,
            &update.changed_fields,
        )
        .map_err(AppError::Deserialization)?;
        Ok(Self::from_price_data(epic, &data))
    }

    /// The quote after `update`: fields the update carries replace the old
    /// ones, fields it leaves out keep their value, as `MERGE` mode means.
    #[must_use]
    pub fn merged(previous: Option<&Self>, epic: &str, update: &PriceData) -> Self {
        let fields = &update.fields;
        let flag = fields.dealing_flag.as_ref().and_then(|flag| {
            serde_json::to_value(flag)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
        });
        Self {
            epic: epic.to_string(),
            bid: fields.bid_price1.or_else(|| previous.and_then(|p| p.bid)),
            offer: fields.ask_price1.or_else(|| previous.and_then(|p| p.offer)),
            dealing_flag: flag.or_else(|| previous.and_then(|p| p.dealing_flag.clone())),
            timestamp: fields
                .timestamp
                .or_else(|| previous.and_then(|p| p.timestamp)),
            received_at: Utc::now(),
        }
    }

    /// How old the quote is.
    #[must_use]
    pub fn age(&self) -> chrono::Duration {
        Utc::now() - self.received_at
    }
}

/// The instrument to drop to make room: the one used least recently.
#[must_use]
pub fn least_recently_used<'a, I>(entries: I) -> Option<String>
where
    I: IntoIterator<Item = (&'a String, Instant)>,
{
    entries
        .into_iter()
        .min_by_key(|(_, last_used)| *last_used)
        .map(|(epic, _)| epic.clone())
}

/// One subscribed instrument.
struct Entry {
    /// The latest quote; `None` until the snapshot arrives.
    latest: watch::Receiver<Option<StreamQuote>>,
    /// Sender for `latest`, retained so a replaced session can immediately
    /// clear any stale cached quote from the previous session.
    quote_tx: watch::Sender<Option<StreamQuote>>,
    /// The task that owns the subscription. Dropping its update stream, by
    /// stopping it, is what unsubscribes.
    task: JoinHandle<()>,
    /// When a caller last asked for this instrument.
    last_used: Instant,
    /// When this subscription entry was created (or reset on session replace).
    created_at: Instant,
    /// Flips to `true` once `SubscriptionEvent::Activated` (`SUBOK`) or an
    /// update arrives; reset to `false` if the underlying session is replaced.
    activated: Arc<AtomicBool>,
    /// Session `uncertain_epoch` at the time this entry was created or reset.
    created_uncertain_epoch: u64,
}

/// The open session, with the task draining its events.
struct Session {
    /// Monotonic identifier so a dying event task from a previous session can
    /// never mutate a newer session's state.
    id: u64,
    client: LsClient,
    /// The account the session streams for: pricing items name it.
    account_id: String,
    events: JoinHandle<()>,
    /// Turns `false` once the session is closed for good.
    alive: watch::Receiver<bool>,
    /// `true` while the Lightstreamer transport is connected; flips to `false`
    /// on `SessionEvent::Disconnected` and back to `true` on `Connected`.
    connected: Arc<AtomicBool>,
    /// Incremented whenever `SessionEvent::RequestOutcomeUncertain` is
    /// observed on this session.
    uncertain_epoch: Arc<AtomicU64>,
}

/// Per-EPIC recovery state for unactivated subscriptions.
#[derive(Debug, Clone, Copy)]
struct RecoveryState {
    attempts: u32,
    cooldown_until: Option<Instant>,
}

/// Where the streamer is.
enum State {
    /// No session yet, or the last one ended.
    Idle,
    /// A session is open.
    Open(Session),
    /// [`QuoteStreamer::close`] was called; nothing more is opened.
    Closed,
}

struct StreamerState {
    session: State,
    entries: HashMap<String, Entry>,
    /// Consecutive unactivated recovery attempts per EPIC in the current
    /// session; cleared on activation, session connect/reopen, or close.
    recovery_attempts: HashMap<String, RecoveryState>,
    next_session_id: u64,
}

impl StreamerState {
    /// Updates state when the underlying Lightstreamer transport connects or
    /// replaces the session.
    ///
    /// Always clears `recovery_attempts` so EPICs that hit the limit during an
    /// outage or transient slowdown can recover immediately once the session is
    /// back. When `replaced` is `true` (`Continuity::Replaced`), resets every
    /// entry's `activated` flag, clears its cached quote, and restarts its
    /// activation deadline because `lightstreamer-rs` re-subscribes all items
    /// on the replacement session.
    fn on_session_connected(&mut self, replaced: bool, now: Instant, current_uncertain_epoch: u64) {
        self.recovery_attempts.clear();
        if replaced {
            for entry in self.entries.values_mut() {
                entry.activated.store(false, Ordering::Release);
                let _ = entry.quote_tx.send(None);
                entry.created_at = now;
                entry.created_uncertain_epoch = current_uncertain_epoch;
            }
        }
    }

    /// Checks whether an existing entry for `epic` can be reused or must be
    /// retired before subscribing afresh.
    ///
    /// Returns `Ok(Some(rx))` when the existing entry is healthy (or still
    /// within its activation grace window, or while the transport is
    /// disconnected), `Ok(None)` when no entry exists or a finished / stale
    /// unactivated entry has been retired (its task aborted and awaited so the
    /// underlying subscription stream is dropped before replacement), and
    /// `Err(AppError::WebSocketError(_))` when consecutive unactivated
    /// recoveries for `epic` exceed [`MAX_UNACTIVATED_RECOVERIES`] and the
    /// cooldown window has not yet elapsed.
    async fn resolve_existing_entry(
        &mut self,
        epic: &str,
        now: Instant,
        activation_timeout: Duration,
        recovery_cooldown: Duration,
        current_uncertain_epoch: u64,
        session_connected: bool,
    ) -> Result<Option<watch::Receiver<Option<StreamQuote>>>, AppError> {
        if self
            .entries
            .get(epic)
            .is_some_and(|entry| entry.task.is_finished())
        {
            if let Some(entry) = self.entries.remove(epic) {
                let _ = entry.task.await;
            }
            return Ok(None);
        }

        if let Some(entry) = self.entries.get_mut(epic) {
            if entry.activated.load(Ordering::Acquire) {
                self.recovery_attempts.remove(epic);
                entry.last_used = now;
                return Ok(Some(entry.latest.clone()));
            }

            // Never retire or burn recovery attempts while the transport is
            // disconnected: `lightstreamer-rs` is reconnecting and no `SUBOK`
            // can arrive until the connection is back.
            if !session_connected {
                entry.last_used = now;
                return Ok(Some(entry.latest.clone()));
            }

            let elapsed = now.saturating_duration_since(entry.created_at);
            if elapsed < activation_timeout {
                entry.last_used = now;
                return Ok(Some(entry.latest.clone()));
            }

            // Entry never received `SUBOK` within `activation_timeout`: retire
            // the old subscription BEFORE replacing it so a delayed `SUBOK`
            // cannot leave a duplicate live subscription running.
            let had_uncertain = current_uncertain_epoch > entry.created_uncertain_epoch;
            if let Some(old_entry) = self.entries.remove(epic) {
                old_entry.task.abort();
                let _ = old_entry.task.await;
            }

            let rec = self
                .recovery_attempts
                .entry(epic.to_string())
                .or_insert(RecoveryState {
                    attempts: 0,
                    cooldown_until: None,
                });
            rec.attempts += 1;
            let count = rec.attempts;
            if count > MAX_UNACTIVATED_RECOVERIES {
                rec.cooldown_until = Some(now + recovery_cooldown);
                warn!(
                    epic,
                    attempts = count - 1,
                    had_uncertain,
                    cooldown_secs = recovery_cooldown.as_secs(),
                    "quote subscription failed to activate after bounded recovery attempts; entering cooldown"
                );
                return Err(AppError::WebSocketError(format!(
                    "quote subscription for {epic} failed to activate after {MAX_UNACTIVATED_RECOVERIES} recovery attempts"
                )));
            }

            warn!(
                epic,
                attempt = count,
                max_attempts = MAX_UNACTIVATED_RECOVERIES,
                had_uncertain,
                "retiring unactivated quote subscription and re-subscribing"
            );
            return Ok(None);
        }

        if let Some(rec) = self.recovery_attempts.get(epic).copied()
            && rec.attempts > MAX_UNACTIVATED_RECOVERIES
        {
            if rec.cooldown_until.is_some_and(|until| now < until) {
                return Err(AppError::WebSocketError(format!(
                    "quote subscription for {epic} failed to activate after {MAX_UNACTIVATED_RECOVERIES} recovery attempts"
                )));
            }
            // Cooldown elapsed: allow a fresh subscription attempt.
            self.recovery_attempts.remove(epic);
        }

        Ok(None)
    }
}

/// Spawns the background task draining a single `PRICE:` subscription stream.
fn spawn_subscription_task<S>(
    name: String,
    mut updates: S,
    tx: watch::Sender<Option<StreamQuote>>,
    activated: Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()>
where
    S: Stream<Item = SubscriptionEvent> + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            if *shutdown.borrow_and_update() {
                let _ = tx.send(None);
                return;
            }
            let event = tokio::select! {
                _ = shutdown.changed() => {
                    let _ = tx.send(None);
                    return;
                }
                event = updates.next() => event,
            };
            let Some(event) = event else {
                let _ = tx.send(None);
                return;
            };
            match event {
                SubscriptionEvent::Update(update) => {
                    activated.store(true, Ordering::Release);
                    let streaming_update = StreamingUpdate::from(update.as_ref());
                    match StreamQuote::try_from_streaming_update(&name, &streaming_update) {
                        Ok(next) => {
                            if tx.send(Some(next)).is_err() {
                                return;
                            }
                        }
                        Err(err) => {
                            warn!(
                                epic = %name,
                                error = %err,
                                "ignoring malformed PRICE update; preserving previous quote and age"
                            );
                        }
                    }
                }
                // Continuity-loss events: invalidate the cached quote so
                // callers never read a stale price from a replaced session,
                // cleared snapshot, deferred bind, or undecodable frame.
                SubscriptionEvent::Activated { .. } => {
                    activated.store(true, Ordering::Release);
                    debug!(epic = %name, "quote subscription activated; awaiting fresh snapshot");
                    if tx.send(None).is_err() {
                        return;
                    }
                }
                SubscriptionEvent::SnapshotCleared { .. }
                | SubscriptionEvent::Deferred { .. }
                | SubscriptionEvent::Undecodable { .. } => {
                    warn!(
                        epic = %name,
                        event = ?event,
                        "quote subscription continuity lost; invalidating cached quote"
                    );
                    if tx.send(None).is_err() {
                        return;
                    }
                }
                SubscriptionEvent::Rejected(e) => {
                    warn!(epic = %name, error = %e, "IG refused the quote subscription");
                    let _ = tx.send(None);
                    return;
                }
                SubscriptionEvent::Unsubscribed => {
                    let _ = tx.send(None);
                    return;
                }
                other => debug!(epic = %name, event = ?other, "quote subscription event"),
            }
        }
    })
}

struct Inner {
    client: Client,
    capacity: NonZeroUsize,
    activation_timeout: Duration,
    recovery_cooldown: Duration,
    state: Mutex<StreamerState>,
    shutdown_tx: watch::Sender<bool>,
}

/// Live quotes for up to `capacity` instruments, subscribed on demand.
///
/// Cloning is cheap and every clone shares the session and the
/// subscriptions. Call [`close`](Self::close) to unsubscribe and close the
/// session; every task it spawned stops then.
#[derive(Clone)]
pub struct QuoteStreamer {
    inner: Arc<Inner>,
}

impl QuoteStreamer {
    /// A streamer over `client`'s session, holding at most `capacity`
    /// instruments at once. Nothing is opened until the first quote is
    /// asked for.
    #[must_use]
    pub fn new(client: Client, capacity: NonZeroUsize) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(Inner {
                client,
                capacity,
                activation_timeout: DEFAULT_ACTIVATION_TIMEOUT,
                recovery_cooldown: RECOVERY_COOLDOWN,
                state: Mutex::new(StreamerState {
                    session: State::Idle,
                    entries: HashMap::new(),
                    recovery_attempts: HashMap::new(),
                    next_session_id: 0,
                }),
                shutdown_tx,
            }),
        }
    }

    /// The instruments subscribed right now.
    pub async fn epics(&self) -> Vec<String> {
        let state = self.inner.state.lock().await;
        state.entries.keys().cloned().collect()
    }

    /// The latest quote of `epic`, subscribing to it if it is not yet.
    ///
    /// A freshly subscribed instrument has no quote until IG sends its
    /// snapshot; the call waits up to `wait` for it. `Ok(None)` means none
    /// arrived in time (or IG refused the subscription, which is logged): the
    /// caller should fall back to the REST quote.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::WebSocketError`] when the session cannot be opened
    /// or the subscription cannot be sent, and [`AppError::InvalidInput`] for
    /// an EPIC Lightstreamer rejects as an item name.
    pub async fn quote(&self, epic: &str, wait: Duration) -> Result<Option<StreamQuote>, AppError> {
        let mut latest = self.subscription(epic).await?;
        if let Some(quote) = latest.borrow().clone() {
            return Ok(Some(quote));
        }
        let arrived = tokio::time::timeout(wait, latest.wait_for(Option::is_some)).await;
        Ok(match arrived {
            Ok(Ok(quote)) => quote.clone(),
            // The subscription ended (refused, or the session closed) or the
            // snapshot is late: either way there is no quote to give.
            Ok(Err(_)) | Err(_) => None,
        })
    }

    /// The receiver of `epic`'s quotes, subscribing when needed.
    async fn subscription(
        &self,
        epic: &str,
    ) -> Result<watch::Receiver<Option<StreamQuote>>, AppError> {
        let mut guard = self.inner.state.lock().await;

        // A session that ended takes its subscriptions with it.
        let alive = match &guard.session {
            State::Open(session) => *session.alive.borrow(),
            State::Idle => false,
            State::Closed => {
                return Err(AppError::WebSocketError(
                    "the quote streamer is closed".to_string(),
                ));
            }
        };
        if !alive {
            for (_, entry) in guard.entries.drain() {
                entry.task.abort();
            }
            guard.recovery_attempts.clear();
            if let State::Open(session) = std::mem::replace(&mut guard.session, State::Idle) {
                session.events.abort();
            }
            guard.next_session_id += 1;
            let session_id = guard.next_session_id;
            guard.session = State::Open(self.open_session(session_id).await?);
        }
        let (current_uncertain_epoch, session_connected) = match &guard.session {
            State::Open(session) => (
                session.uncertain_epoch.load(Ordering::Acquire),
                session.connected.load(Ordering::Acquire),
            ),
            _ => {
                return Err(AppError::WebSocketError(
                    "streaming session not initialized".to_string(),
                ));
            }
        };

        let now = Instant::now();
        if let Some(rx) = guard
            .resolve_existing_entry(
                epic,
                now,
                self.inner.activation_timeout,
                self.inner.recovery_cooldown,
                current_uncertain_epoch,
                session_connected,
            )
            .await?
        {
            return Ok(rx);
        }

        while guard.entries.len() >= self.inner.capacity.get() {
            let Some(victim) =
                least_recently_used(guard.entries.iter().map(|(epic, e)| (epic, e.last_used)))
            else {
                break;
            };
            if let Some(entry) = guard.entries.remove(&victim) {
                entry.task.abort();
                let _ = entry.task.await;
                debug!(epic = %victim, "quote subscription dropped to make room");
            }
        }

        let State::Open(session) = &guard.session else {
            return Err(AppError::WebSocketError(
                "streaming session not initialized".to_string(),
            ));
        };

        let fields = HashSet::from([
            StreamingPriceField::BidPrice1,
            StreamingPriceField::AskPrice1,
            StreamingPriceField::DlgFlag,
            StreamingPriceField::Timestamp,
        ]);
        // The data adapter's name is server configuration, overridable the
        // way `StreamerClient::price_subscribe` allows.
        let adapter = std::env::var("IG_PRICING_ADAPTER").unwrap_or_else(|_| "Pricing".to_string());
        let subscription = Subscription::new(
            SubscriptionMode::Merge,
            ItemGroup::from_items(vec![format!("PRICE:{}:{epic}", session.account_id)])?,
            FieldSchema::from_fields(get_streaming_price_fields(&fields))?,
        )
        .with_data_adapter(adapter)
        .with_snapshot(Snapshot::On);
        let updates = session.client.subscribe(subscription).await?;

        let (tx, rx) = watch::channel(None::<StreamQuote>);
        let activated = Arc::new(AtomicBool::new(false));
        let shutdown = self.inner.shutdown_tx.subscribe();
        let task = spawn_subscription_task(
            epic.to_string(),
            updates,
            tx.clone(),
            Arc::clone(&activated),
            shutdown,
        );
        let created_at = Instant::now();
        guard.entries.insert(
            epic.to_string(),
            Entry {
                latest: rx.clone(),
                quote_tx: tx,
                task,
                last_used: created_at,
                created_at,
                activated,
                created_uncertain_epoch: current_uncertain_epoch,
            },
        );
        debug!(
            epic,
            subscribed = guard.entries.len(),
            "quote subscription added"
        );
        Ok(rx)
    }

    /// Opens a session with the client's current streaming credentials.
    ///
    /// Asked for afresh on every open: the Lightstreamer password is the
    /// REST session's token pair, which IG rotates.
    async fn open_session(&self, session_id: u64) -> Result<Session, AppError> {
        let ws_info = self.inner.client.ws_info().await?;
        let config = ClientConfig::builder(ServerAddress::try_new(ws_info.server.as_str())?)
            .with_credentials(Credentials::new(
                ws_info.account_id.as_str(),
                ws_info.get_ws_password(),
            ))
            .build()?;
        let (client, mut events) = LsClient::connect(config).await?;
        info!(
            account_id = %crate::utils::id::mask_account_id(&ws_info.account_id),
            "quote streaming session opened"
        );

        let (alive_tx, alive) = watch::channel(true);
        let connected = Arc::new(AtomicBool::new(true));
        let uncertain_epoch = Arc::new(AtomicU64::new(0));
        let events_connected = Arc::clone(&connected);
        let events_uncertain = Arc::clone(&uncertain_epoch);
        let inner_weak = Arc::downgrade(&self.inner);
        let mut shutdown = self.inner.shutdown_tx.subscribe();
        let events = tokio::spawn(async move {
            loop {
                if *shutdown.borrow_and_update() {
                    break;
                }
                let event = tokio::select! {
                    _ = shutdown.changed() => break,
                    event = events.next() => event,
                };
                match event {
                    None => break,
                    Some(SessionEvent::Connected(conn)) => {
                        events_connected.store(true, Ordering::Release);
                        let replaced = matches!(conn.continuity, Continuity::Replaced { .. });
                        if replaced {
                            warn!(
                                continuity = ?conn.continuity,
                                "quote streaming session replaced; resetting subscription activation and clearing cached quotes"
                            );
                        } else {
                            debug!(
                                continuity = ?conn.continuity,
                                "quote streaming session connected"
                            );
                        }
                        if let Some(inner) = inner_weak.upgrade() {
                            let mut guard = inner.state.lock().await;
                            let is_current = matches!(
                                &guard.session,
                                State::Open(s) if s.id == session_id
                            );
                            if is_current {
                                let epoch = events_uncertain.load(Ordering::Acquire);
                                guard.on_session_connected(replaced, Instant::now(), epoch);
                            }
                        }
                    }
                    Some(SessionEvent::Closed(reason)) => {
                        events_connected.store(false, Ordering::Release);
                        warn!(?reason, "quote streaming session closed");
                        break;
                    }
                    Some(SessionEvent::Disconnected { reason, retry_in }) => {
                        events_connected.store(false, Ordering::Release);
                        warn!(?reason, ?retry_in, "quote streaming session disconnected");
                    }
                    Some(SessionEvent::RequestRejected(e)) => {
                        warn!(error = %e, "IG refused a quote streaming control request");
                    }
                    Some(SessionEvent::RequestNotSent { reason }) => {
                        warn!(%reason, "a quote streaming control request never left the client");
                    }
                    Some(SessionEvent::RequestOutcomeUncertain { reason }) => {
                        events_uncertain.fetch_add(1, Ordering::Release);
                        warn!(
                            %reason,
                            "a quote streaming control request outcome is uncertain; subscription state may be stale"
                        );
                    }
                    Some(other) => debug!(event = ?other, "quote streaming session event"),
                }
            }
            events_connected.store(false, Ordering::Release);
            let _ = alive_tx.send(false);
        });
        Ok(Session {
            id: session_id,
            client,
            account_id: ws_info.account_id.clone(),
            events,
            alive,
            connected,
            uncertain_epoch,
        })
    }

    /// Unsubscribes everything and closes the session. Later quotes fail.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::WebSocketError`] when the session does not close
    /// cleanly; the tasks are stopped either way.
    pub async fn close(&self) -> Result<(), AppError> {
        // Publish shutdown BEFORE acquiring `state.lock()` using `send_replace`
        // (which persists `true` even when zero receivers exist yet), so any
        // in-flight subscription setup holding `state` sees shutdown
        // immediately when it subscribes. Then transition to `Closed`, drain
        // entries, and take the open session under the lock, and join tasks /
        // disconnect *outside* the lock.
        self.inner.shutdown_tx.send_replace(true);
        let (drained_entries, open_session) = {
            let mut guard = self.inner.state.lock().await;
            let drained: Vec<Entry> = guard.entries.drain().map(|(_, entry)| entry).collect();
            guard.recovery_attempts.clear();
            let session = match std::mem::replace(&mut guard.session, State::Closed) {
                State::Open(session) => Some(session),
                State::Idle | State::Closed => None,
            };
            (drained, session)
        };

        for mut entry in drained_entries {
            if tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, &mut entry.task)
                .await
                .is_err()
            {
                entry.task.abort();
                let _ = entry.task.await;
            }
        }
        if let Some(mut session) = open_session {
            if tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, &mut session.events)
                .await
                .is_err()
            {
                session.events.abort();
                let _ = session.events.await;
            }
            session.client.disconnect().await.map_err(|e| {
                error!(error = %e, "quote streaming session did not close cleanly");
                AppError::from(e)
            })?;
            info!("quote streaming session closed");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::price::PriceFields;

    fn update(bid: Option<f64>, offer: Option<f64>, timestamp: Option<i64>) -> PriceData {
        PriceData {
            fields: PriceFields {
                bid_price1: bid,
                ask_price1: offer,
                timestamp,
                ..PriceFields::default()
            },
            ..PriceData::default()
        }
    }

    #[test]
    fn a_merge_update_keeps_the_fields_it_leaves_out() {
        let first = StreamQuote::merged(
            None,
            "DO.D.OTCDDAX.105.IP",
            &update(Some(68.9), Some(72.0), Some(1_792_731_600_000)),
        );
        assert_eq!(
            (first.bid, first.offer, first.timestamp),
            (Some(68.9), Some(72.0), Some(1_792_731_600_000))
        );
        let next = StreamQuote::merged(
            Some(&first),
            "DO.D.OTCDDAX.105.IP",
            &update(Some(69.4), None, None),
        );
        assert_eq!(next.bid, Some(69.4));
        assert_eq!(next.offer, Some(72.0));
        assert_eq!(next.timestamp, Some(1_792_731_600_000));
    }

    #[test]
    fn the_least_recently_used_instrument_makes_room() {
        let now = Instant::now();
        let (a, b, c) = ("A".to_string(), "B".to_string(), "C".to_string());
        let entries = [
            (&a, now),
            (&b, now - Duration::from_secs(30)),
            (&c, now - Duration::from_secs(5)),
        ];
        assert_eq!(least_recently_used(entries), Some("B".to_string()));
        assert_eq!(least_recently_used(Vec::<(&String, Instant)>::new()), None);
    }

    /// Regression for #133: invalid PRICE ticks (non-numeric bid or unknown
    /// dealing flag) must fail conversion so callers do not publish stale
    /// values or advance `received_at`; explicit `None` clears the field.
    #[test]
    fn test_try_from_streaming_update_rejects_malformed_and_honors_explicit_clear() {
        use std::collections::HashMap;

        let make_update = |pairs: &[(&str, Option<&str>)]| {
            let fields: HashMap<String, Option<String>> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.map(str::to_string)))
                .collect();
            StreamingUpdate {
                item_name: Some("PRICE:ACC:IX.D.FTSE.DAILY.IP".to_string()),
                item_pos: 1,
                is_snapshot: true,
                fields: fields.clone(),
                changed_fields: fields,
            }
        };

        // 1) Valid tick succeeds.
        let valid = make_update(&[
            ("BIDPRICE1", Some("100.5")),
            ("ASKPRICE1", Some("101.0")),
            ("DLG_FLAG", Some("DEAL")),
            ("TIMESTAMP", Some("1792731600000")),
        ]);
        let q1 = StreamQuote::try_from_streaming_update("IX.D.FTSE.DAILY.IP", &valid)
            .expect("valid tick");
        assert_eq!(q1.bid, Some(100.5));
        assert_eq!(q1.offer, Some(101.0));
        assert_eq!(q1.dealing_flag.as_deref(), Some("DEAL"));

        // 2) Malformed numeric bid is rejected (cannot refresh quote age).
        let bad_bid = make_update(&[
            ("BIDPRICE1", Some("not-a-number")),
            ("ASKPRICE1", Some("101.0")),
        ]);
        assert!(StreamQuote::try_from_streaming_update("IX.D.FTSE.DAILY.IP", &bad_bid).is_err());

        // 3) Unknown dealing flag is rejected.
        let bad_flag = make_update(&[
            ("BIDPRICE1", Some("100.5")),
            ("DLG_FLAG", Some("UNKNOWN_FLAG")),
        ]);
        assert!(StreamQuote::try_from_streaming_update("IX.D.FTSE.DAILY.IP", &bad_flag).is_err());

        // 4) Explicit null bid clears bid to None while keeping offer.
        let cleared_bid = make_update(&[
            ("BIDPRICE1", None),
            ("ASKPRICE1", Some("101.5")),
            ("DLG_FLAG", Some("DEAL")),
        ]);
        let q2 = StreamQuote::try_from_streaming_update("IX.D.FTSE.DAILY.IP", &cleared_bid)
            .expect("explicit null bid is valid");
        assert_eq!(q2.bid, None);
        assert_eq!(q2.offer, Some(101.5));
    }

    /// Regression for #134: `close()` before any quote, repeated `close()`,
    /// `quote()` after `close()`, and `close()` racing with a registered task
    /// whose shutdown receiver subscribed after `send_replace(true)` all finish
    /// cleanly within timeout.
    #[tokio::test]
    async fn test_quote_streamer_close_is_idempotent_and_signals_late_receivers() {
        let cfg = crate::application::config::Config::from_credentials(
            crate::application::config::Credentials::new(
                "u".into(),
                "p".into(),
                "ACC".into(),
                "k".into(),
            ),
        );
        let client = Client::with_config(cfg).expect("client builds");
        let streamer = QuoteStreamer::new(client, NonZeroUsize::new(4).expect("non-zero"));

        // Pause setup while holding the state lock, start `close()` from
        // another clone so `shutdown_tx.send_replace(true)` runs BEFORE the
        // silent task subscribes, then register that silent task and release
        // the lock. Both `close()` and the late task must exit cleanly.
        let (tx_exited, rx_exited) = tokio::sync::oneshot::channel::<()>();
        let close_handle = {
            let mut guard = streamer.inner.state.lock().await;
            let clone1 = streamer.clone();
            let handle = tokio::spawn(async move { clone1.close().await });
            // Wait until `close()` has broadcast `true` on `shutdown_tx` and is
            // blocked waiting for `state.lock()`.
            let mut probe = streamer.inner.shutdown_tx.subscribe();
            tokio::time::timeout(Duration::from_secs(1), probe.wait_for(|&closed| closed))
                .await
                .expect("close must signal shutdown_tx before acquiring state lock")
                .expect("shutdown channel open");

            // Now subscribe AFTER `send_replace(true)` and register a silent task.
            let mut late_rx = streamer.inner.shutdown_tx.subscribe();
            let task = tokio::spawn(async move {
                if *late_rx.borrow_and_update() {
                    let _ = tx_exited.send(());
                    return;
                }
                let _ = late_rx.changed().await;
                let _ = tx_exited.send(());
            });
            let (tx, rx) = watch::channel(None::<StreamQuote>);
            let now = Instant::now();
            guard.entries.insert(
                "IX.D.FTSE.DAILY.IP".to_string(),
                Entry {
                    latest: rx,
                    quote_tx: tx,
                    task,
                    last_used: now,
                    created_at: now,
                    activated: Arc::new(AtomicBool::new(false)),
                    created_uncertain_epoch: 0,
                },
            );
            handle
        };

        // Concurrent second close + the in-flight first close must both finish.
        let clone2 = streamer.clone();
        let (r1, r2) = tokio::time::timeout(Duration::from_secs(2), async move {
            let (first, second) = tokio::join!(close_handle, clone2.close());
            (first.expect("first close task joined"), second)
        })
        .await
        .expect("concurrent close must not deadlock");
        assert!(r1.is_ok(), "first close: {r1:?}");
        assert!(r2.is_ok(), "second close: {r2:?}");
        tokio::time::timeout(Duration::from_secs(1), rx_exited)
            .await
            .expect("late-subscribed silent task must exit on close")
            .expect("exit signal sent");
        assert!(streamer.epics().await.is_empty());

        // Subsequent quote() must fail immediately with closed error.
        let err = streamer
            .quote("IX.D.FTSE.DAILY.IP", Duration::from_millis(50))
            .await
            .expect_err("quote after close must fail");
        assert!(matches!(err, AppError::WebSocketError(_)));
    }

    /// Test helper stream that sets `dropped` to `true` when dropped, modelling
    /// `lightstreamer_rs::SubscriptionStream`'s unsubscribe-on-drop contract.
    struct DropProbeStream {
        rx: tokio::sync::mpsc::UnboundedReceiver<SubscriptionEvent>,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for DropProbeStream {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl Stream for DropProbeStream {
        type Item = SubscriptionEvent;

        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx)
        }
    }

    fn insert_mock_entry(
        state: &mut StreamerState,
        epic: &str,
        created_at: Instant,
        created_uncertain_epoch: u64,
        shutdown: watch::Receiver<bool>,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<SubscriptionEvent>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    ) {
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let stream = DropProbeStream {
            rx: event_rx,
            dropped: Arc::clone(&dropped),
        };
        let (quote_tx, quote_rx) = watch::channel(None::<StreamQuote>);
        let activated = Arc::new(AtomicBool::new(false));
        let task = spawn_subscription_task(
            epic.to_string(),
            stream,
            quote_tx.clone(),
            Arc::clone(&activated),
            shutdown,
        );
        state.entries.insert(
            epic.to_string(),
            Entry {
                latest: quote_rx,
                quote_tx,
                task,
                last_used: created_at,
                created_at,
                activated: Arc::clone(&activated),
                created_uncertain_epoch,
            },
        );
        (event_tx, activated, dropped)
    }

    /// Regression for #157: when a subscribe control request has an uncertain
    /// outcome and no `SUBOK` ever arrives, `QuoteStreamer` retires (drops) the
    /// old subscription stream before replacing it, does not burn attempts
    /// while disconnected, bounds consecutive recoveries per EPIC, and allows a
    /// fresh attempt once the cooldown expires (or on reconnect).
    #[tokio::test]
    async fn test_unactivated_entry_after_uncertain_outcome_retires_and_bounds_recovery() {
        let epic = "IX.D.DAX.DAILY.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = StreamerState {
            session: State::Idle,
            entries: HashMap::new(),
            recovery_attempts: HashMap::new(),
            next_session_id: 1,
        };

        let base = Instant::now();
        let (_tx0, _act0, dropped0) =
            insert_mock_entry(&mut state, epic, base, 0, shutdown_tx.subscribe());

        // While the transport is disconnected, never retire or count attempts
        // even past `activation_timeout`.
        let while_down = state
            .resolve_existing_entry(epic, base + timeout * 5, timeout, cooldown, 1, false)
            .await
            .expect("disconnected transport must not fail or count attempts");
        assert!(while_down.is_some());
        assert!(!dropped0.load(Ordering::SeqCst));
        assert!(state.recovery_attempts.is_empty());

        // Within the activation grace window, the pending entry is reused so a
        // delayed SUBOK still has time to arrive.
        let reused = state
            .resolve_existing_entry(
                epic,
                base + Duration::from_secs(1),
                timeout,
                cooldown,
                1,
                true,
            )
            .await
            .expect("within grace window succeeds");
        assert!(reused.is_some(), "entry must be reused within grace window");
        assert!(!dropped0.load(Ordering::SeqCst));

        // After `activation_timeout` with no activation (and uncertain epoch
        // advanced), the old stream must be dropped before replacement.
        let replaced = state
            .resolve_existing_entry(epic, base + timeout, timeout, cooldown, 1, true)
            .await
            .expect("first bounded recovery succeeds");
        assert!(replaced.is_none(), "stale entry must be retired");
        assert!(
            dropped0.load(Ordering::SeqCst),
            "old subscription stream must be dropped (unsubscribed) before replacement"
        );
        assert_eq!(
            state.recovery_attempts.get(epic).map(|r| r.attempts),
            Some(1)
        );

        // Exhaust the remaining bounded recovery attempts.
        for attempt in 2..=MAX_UNACTIVATED_RECOVERIES {
            let t = base + timeout * attempt;
            let (_tx, _act, dropped) =
                insert_mock_entry(&mut state, epic, t, 1, shutdown_tx.subscribe());
            let res = state
                .resolve_existing_entry(epic, t + timeout, timeout, cooldown, 2, true)
                .await
                .expect("recovery within cap succeeds");
            assert!(res.is_none());
            assert!(dropped.load(Ordering::SeqCst));
            assert_eq!(
                state.recovery_attempts.get(epic).map(|r| r.attempts),
                Some(attempt)
            );
        }

        // One more unactivated failure exceeds MAX_UNACTIVATED_RECOVERIES and
        // enters cooldown, rejecting subsequent calls during the cooldown.
        let t_final = base + timeout * (MAX_UNACTIVATED_RECOVERIES + 1);
        let (_tx_last, _act_last, dropped_last) =
            insert_mock_entry(&mut state, epic, t_final, 2, shutdown_tx.subscribe());
        let err = state
            .resolve_existing_entry(epic, t_final + timeout, timeout, cooldown, 3, true)
            .await
            .expect_err("exceeding recovery cap must return an error");
        assert!(matches!(err, AppError::WebSocketError(_)));
        assert!(
            dropped_last.load(Ordering::SeqCst),
            "retired entry stream must be dropped even when recovery cap is exceeded"
        );

        let err_during_cooldown = state
            .resolve_existing_entry(
                epic,
                t_final + timeout + Duration::from_secs(5),
                timeout,
                cooldown,
                3,
                true,
            )
            .await
            .expect_err("subsequent calls during cooldown must stay bounded");
        assert!(matches!(err_during_cooldown, AppError::WebSocketError(_)));

        // Once the cooldown elapses, a fresh subscription attempt is allowed.
        let after_cooldown = state
            .resolve_existing_entry(
                epic,
                t_final + timeout + cooldown,
                timeout,
                cooldown,
                3,
                true,
            )
            .await
            .expect("cooldown expiry must allow a fresh attempt");
        assert!(after_cooldown.is_none());
        assert!(!state.recovery_attempts.contains_key(epic));
    }

    /// Regression for #157: when a delayed `SUBOK` (`SubscriptionEvent::Activated`)
    /// arrives after `RequestOutcomeUncertain`, the entry is marked activated
    /// so recovery never retires or duplicates a healthy subscription.
    #[tokio::test]
    async fn test_delayed_subok_prevents_recovery_and_avoids_duplication() {
        let epic = "IX.D.FTSE.DAILY.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = StreamerState {
            session: State::Idle,
            entries: HashMap::new(),
            recovery_attempts: HashMap::from([(
                epic.to_string(),
                RecoveryState {
                    attempts: 2,
                    cooldown_until: None,
                },
            )]),
            next_session_id: 1,
        };

        let base = Instant::now();
        let (event_tx, activated, dropped) =
            insert_mock_entry(&mut state, epic, base, 0, shutdown_tx.subscribe());

        // Deliver a delayed SUBOK after an uncertain outcome.
        event_tx
            .send(SubscriptionEvent::Activated {
                item_count: 1,
                field_count: 4,
                command_fields: None,
            })
            .expect("send delayed Activated");

        // Wait until the subscription task processes Activated.
        tokio::time::timeout(Duration::from_secs(1), async {
            while !activated.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("subscription task must observe delayed SUBOK");

        // Even well past `activation_timeout` with an advanced uncertain epoch,
        // the healthy subscription must be kept (never retired or duplicated)
        // and its prior recovery counter cleared.
        let kept = state
            .resolve_existing_entry(epic, base + timeout * 3, timeout, cooldown, 5, true)
            .await
            .expect("activated entry stays healthy");
        assert!(kept.is_some(), "healthy activated entry must be reused");
        assert!(
            !dropped.load(Ordering::SeqCst),
            "healthy subscription must not be retired or duplicated"
        );
        assert!(
            !state.recovery_attempts.contains_key(epic),
            "activation must reset consecutive recovery attempts"
        );

        // Clean up task.
        shutdown_tx.send_replace(true);
        if let Some(entry) = state.entries.remove(epic) {
            let _ = entry.task.await;
        }
    }

    /// Regression for #157: when `lightstreamer-rs` replaces a session
    /// (`Continuity::Replaced`), previously activated entries must be reset to
    /// unactivated with their cached quote cleared and activation timer
    /// restarted, so if no second `SUBOK` arrives recovery still runs instead
    /// of returning stale quotes forever.
    #[tokio::test]
    async fn test_replaced_session_resets_activation_clears_quote_and_recovers_if_no_second_subok()
    {
        let epic = "IX.D.NASDAQ.IFD.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = StreamerState {
            session: State::Idle,
            entries: HashMap::new(),
            recovery_attempts: HashMap::from([(
                epic.to_string(),
                RecoveryState {
                    attempts: MAX_UNACTIVATED_RECOVERIES + 1,
                    cooldown_until: Some(Instant::now() + cooldown),
                },
            )]),
            next_session_id: 1,
        };

        let base = Instant::now();
        let (_event_tx, activated, dropped) =
            insert_mock_entry(&mut state, epic, base, 0, shutdown_tx.subscribe());

        // Simulate a healthy activated subscription with a cached quote.
        activated.store(true, Ordering::Release);
        let stale_quote = StreamQuote {
            epic: epic.to_string(),
            bid: Some(20_000.0),
            offer: Some(20_002.0),
            dealing_flag: Some("DEAL".to_string()),
            timestamp: Some(1_797_000_000_000),
            received_at: Utc::now(),
        };
        let _ = state
            .entries
            .get(epic)
            .expect("entry present")
            .quote_tx
            .send(Some(stale_quote));
        assert!(
            state
                .entries
                .get(epic)
                .expect("entry present")
                .latest
                .borrow()
                .is_some()
        );

        // Session is replaced: activation resets, cached quote clears, recovery
        // attempts clear, and the activation timer restarts at `t_replace`.
        let t_replace = base + timeout * 2;
        state.on_session_connected(true, t_replace, 1);

        assert!(
            !activated.load(Ordering::Acquire),
            "replaced session must reset activated to false"
        );
        assert!(
            state
                .entries
                .get(epic)
                .expect("entry present")
                .latest
                .borrow()
                .is_none(),
            "replaced session must clear stale cached quote"
        );
        assert!(
            state.recovery_attempts.is_empty(),
            "reconnecting must clear prior recovery attempts"
        );

        // Within the new grace window after replacement, entry is still waited on.
        let waiting = state
            .resolve_existing_entry(
                epic,
                t_replace + Duration::from_secs(1),
                timeout,
                cooldown,
                2,
                true,
            )
            .await
            .expect("within post-replace grace window");
        assert!(waiting.is_some());
        assert!(!dropped.load(Ordering::SeqCst));

        // Past `t_replace + timeout` with no second SUBOK: old stream is retired
        // so QuoteStreamer re-subscribes afresh.
        let retired = state
            .resolve_existing_entry(epic, t_replace + timeout, timeout, cooldown, 2, true)
            .await
            .expect("recovery after replaced session succeeds");
        assert!(retired.is_none());
        assert!(
            dropped.load(Ordering::SeqCst),
            "unactivated post-replace subscription stream must be dropped before replacement"
        );
        assert_eq!(
            state.recovery_attempts.get(epic).map(|r| r.attempts),
            Some(1)
        );
    }
}
