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
    ServerAddress, SessionEvent, Snapshot, Subscription, SubscriptionEvent, SubscriptionId,
    SubscriptionMode,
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

/// Bounded grace period spent waiting for `SubscriptionEvent::Unsubscribed`
/// after issuing an explicit `Client::unsubscribe(id)` during retirement.
const RETIRE_UNSUB_GRACE: Duration = Duration::from_millis(500);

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

/// Quote tagged with the session generation that produced it so readers
/// immediately reject stale quotes from a replaced session without waiting for
/// the subscription worker to be polled.
type TaggedQuote = Option<(u64, StreamQuote)>;

/// Reads the latest quote only if it belongs to session generation `min_gen`
/// or newer.
#[must_use]
fn current_quote_for_gen(
    latest: &watch::Receiver<TaggedQuote>,
    min_gen: u64,
) -> Option<StreamQuote> {
    latest
        .borrow()
        .as_ref()
        .filter(|(g, _)| *g >= min_gen)
        .map(|(_, q)| q.clone())
}

/// Outcome of retiring a stale unactivated subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetirementOutcome {
    /// Unsubscribe / task teardown is still running.
    Pending,
    /// Unsubscribe was dispatched and the old task exited within the deadline.
    Completed,
    /// Retirement timed out (e.g. Lightstreamer command queue stalled);
    /// callers must NOT start an overlapping replacement subscription.
    Failed,
}

/// One subscribed instrument.
struct Entry {
    /// The latest quote tagged with its session generation; `None` until the
    /// snapshot arrives.
    ///
    /// Its matching `watch::Sender` is owned exclusively by [`Self::task`] so
    /// a `Rejected` / `Unsubscribed` exit drops the sender immediately and
    /// wakes any waiting [`QuoteStreamer::quote`] caller without waiting for
    /// `wait` to expire.
    latest: watch::Receiver<TaggedQuote>,
    /// The task that owns the subscription. Dropping its update stream, by
    /// stopping it, is what unsubscribes on fallback.
    task: JoinHandle<()>,
    /// Lightstreamer subscription handle used to issue an ordered
    /// `Client::unsubscribe(id)` before replacing an unactivated entry.
    subscription_id: Option<SubscriptionId>,
    /// When a caller last asked for this instrument.
    last_used: Instant,
    /// When this subscription entry was created (or reset on connect/replace).
    created_at: Instant,
    /// Highest session generation in which `SubscriptionEvent::Activated`
    /// (`SUBOK`) or an update was observed (`0` means never activated). Only
    /// written by [`Self::task`], so a delayed `on_session_connected` reset
    /// can never clobber a fresh activation from a replacement session.
    activated_gen: Arc<AtomicU64>,
    /// Immutable session generation in which this subscription was created.
    /// Pinned into [`Self::task`] so a paused worker draining buffered events
    /// from an older generation can never tag them with a newer generation.
    entry_gen: u64,
    /// Session `uncertain_epoch` at the time this entry was created or reset.
    created_uncertain_epoch: u64,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The open session, with the task draining its events.
struct Session {
    /// Monotonic identifier so a dying event task from a previous session can
    /// never mutate a newer session's state.
    id: u64,
    client: Arc<LsClient>,
    /// The account the session streams for: pricing items name it.
    account_id: String,
    events: JoinHandle<()>,
    /// Turns `false` once the session is closed for good.
    alive: watch::Receiver<bool>,
    /// `true` while the Lightstreamer transport is connected; flips to `false`
    /// on `SessionEvent::Disconnected` and back to `true` on `Connected`.
    connected: Arc<AtomicBool>,
    /// Monotonic session generation (starts at `1`, incremented immediately on
    /// `SessionEvent::Connected(Continuity::Replaced)` *before* acquiring
    /// `state.lock()`). Tags both `activated_gen` and published quotes.
    session_gen: Arc<AtomicU64>,
    /// Watch channel notified *after* `on_session_connected` + `connected = true`
    /// on `Continuity::Replaced`, so any lone `quote()` caller waiting on an
    /// older-generation receiver wakes up and reacquires a fresh subscription
    /// within its original deadline.
    gen_watch: watch::Receiver<u64>,
    /// Incremented whenever `SessionEvent::RequestOutcomeUncertain` is
    /// observed on this session.
    uncertain_epoch: Arc<AtomicU64>,
}

/// Per-EPIC recovery state for unactivated subscriptions.
#[derive(Debug, Clone, Copy)]
struct RecoveryState {
    attempts: u32,
    cooldown_until: Option<Instant>,
    last_updated: Instant,
}

/// In-flight retirement of a stale unactivated subscription.
struct RetirementHandle {
    /// Session generation in which this retirement was issued. Any retirement
    /// from an older generation is obsolete after `Continuity::Replaced` and
    /// must never block the EPIC on the new session.
    issued_gen: u64,
    done_rx: watch::Receiver<RetirementOutcome>,
    task: JoinHandle<()>,
}

/// Action decided under `state.lock()` for an EPIC lookup.
enum EntryAction {
    /// Reuse existing healthy or within-grace entry.
    Reuse(watch::Receiver<TaggedQuote>),
    /// Another retirement for this EPIC is already in flight; await `done_rx`
    /// outside the lock and re-check (failing if retirement timed out).
    WaitRetirement(watch::Receiver<RetirementOutcome>),
    /// A stale unactivated entry was removed and its attempt reserved;
    /// spawn the retirement task, register it in `retiring`, drop the lock,
    /// await `done_rx`, and re-check (failing if retirement timed out).
    StartRetirement {
        old_entry: Entry,
        retire_tx: watch::Sender<RetirementOutcome>,
        done_rx: watch::Receiver<RetirementOutcome>,
    },
    /// Ready to subscribe afresh.
    Subscribe,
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
    /// In-flight retirements keyed by EPIC so cancelled callers cannot bypass
    /// or duplicate an active unsubscribe before replacement. Completed
    /// handles are reaped across all EPICs on every lookup/eviction.
    retiring: HashMap<String, RetirementHandle>,
    /// EPICs whose retirement failed on the current session (e.g. stalled
    /// unsubscribe dispatch). Blocked from re-subscribing until the session
    /// is replaced or reopened so no overlapping subscription can be started.
    blocked_epics: HashSet<String>,
    /// Consecutive unactivated recovery attempts per EPIC in the current
    /// session; cleared on activation, session connect/reopen, or close.
    recovery_attempts: HashMap<String, RecoveryState>,
    next_session_id: u64,
}

impl StreamerState {
    /// Updates state when the underlying Lightstreamer transport connects or
    /// replaces the session.
    ///
    /// Restarts `created_at` for entries whose `activated_gen < current_gen`
    /// (covering both entries created during an outage on the same session and
    /// entries not yet re-activated on a replaced session, without clobbering
    /// any entry that already received a fresh `SUBOK`/snapshot for
    /// `current_gen` while this handler waited for `state.lock()`).
    ///
    /// Only clears `recovery_attempts` and `blocked_epics` when `replaced` is
    /// `true` (a brand-new server-side session); `Continuity::Preserved` and
    /// `Recovered` keep the same session so repeated reconnects cannot bypass
    /// the per-EPIC recovery cap or unblock a failed retirement.
    fn on_session_connected(
        &mut self,
        current_gen: u64,
        replaced: bool,
        now: Instant,
        current_uncertain_epoch: u64,
    ) {
        if replaced {
            self.recovery_attempts.clear();
            self.blocked_epics.clear();
            // Every retirement issued on an earlier session generation is
            // obsolete once the server replaced the session; abort and drop
            // them so a previous failure or late completion can never block
            // the EPIC on the new session.
            self.retiring.retain(|_, handle| {
                if handle.issued_gen < current_gen {
                    handle.task.abort();
                    false
                } else {
                    true
                }
            });
        }
        for entry in self.entries.values_mut() {
            if entry.activated_gen.load(Ordering::Acquire) < current_gen {
                entry.created_at = now;
                entry.created_uncertain_epoch = current_uncertain_epoch;
            }
        }
    }

    /// Reaps completed or finished (e.g. panicked) retirement handles across
    /// all EPICs so cancelled callers moving to other EPICs cannot accumulate
    /// handles indefinitely.
    ///
    /// Obsolete retirements from an earlier session generation (`issued_gen <
    /// current_gen`) are aborted and dropped without touching `blocked_epics`.
    /// For current-generation retirements, `task.is_finished()` is sampled
    /// *before* reading `done_rx` so a task that sends `Completed` and exits
    /// concurrently can never be misread as `Pending` + finished.
    fn reap_finished_retirements(&mut self, current_gen: u64) {
        let blocked = &mut self.blocked_epics;
        self.retiring.retain(|epic, handle| {
            if handle.issued_gen < current_gen {
                handle.task.abort();
                return false;
            }
            let finished = handle.task.is_finished();
            let outcome = *handle.done_rx.borrow();
            match outcome {
                RetirementOutcome::Completed => false,
                RetirementOutcome::Pending | RetirementOutcome::Failed if !finished => true,
                RetirementOutcome::Pending | RetirementOutcome::Failed => {
                    blocked.insert(epic.clone());
                    false
                }
            }
        });
    }

    /// Evicts expired cooldowns and bounds the number of retained
    /// `recovery_attempts` entries for inactive/evicted EPICs.
    fn prune_recovery_attempts(&mut self, now: Instant, max_retained: usize) {
        self.recovery_attempts.retain(|_, rec| {
            rec.cooldown_until.is_none_or(|until| now < until)
                || rec.attempts <= MAX_UNACTIVATED_RECOVERIES
        });
        while self.recovery_attempts.len() > max_retained {
            let victim = self
                .recovery_attempts
                .iter()
                .filter(|(epic, _)| !self.entries.contains_key(*epic))
                .min_by_key(|(_, rec)| rec.last_updated)
                .map(|(epic, _)| epic.clone())
                .or_else(|| {
                    self.recovery_attempts
                        .iter()
                        .min_by_key(|(_, rec)| rec.last_updated)
                        .map(|(epic, _)| epic.clone())
                });
            let Some(victim) = victim else {
                break;
            };
            self.recovery_attempts.remove(&victim);
        }
    }

    /// Evicts least-recently-used entries until `self.entries.len() < capacity`.
    ///
    /// Clears `recovery_attempts` for any evicted entry that had already
    /// activated in `current_gen` so re-subscribing to it later starts with a
    /// fresh recovery budget, reaps finished retirements across all EPICs, and
    /// bounds retained counters for evicted EPICs.
    fn evict_lru_to_make_room(
        &mut self,
        capacity: usize,
        now: Instant,
        current_gen: u64,
    ) -> Vec<Entry> {
        self.reap_finished_retirements(current_gen);
        let mut evicted = Vec::new();
        while self.entries.len() >= capacity {
            let Some(victim) =
                least_recently_used(self.entries.iter().map(|(epic, e)| (epic, e.last_used)))
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&victim) {
                if entry.activated_gen.load(Ordering::Acquire) >= current_gen {
                    self.recovery_attempts.remove(&victim);
                }
                debug!(epic = %victim, "quote subscription dropped to make room");
                evicted.push(entry);
            }
        }
        let max_retained = capacity.saturating_mul(4).max(64);
        self.prune_recovery_attempts(now, max_retained);
        evicted
    }

    /// Decides synchronously under `state.lock()` how to handle an EPIC
    /// request: reuse an active entry, wait on an in-flight retirement,
    /// start retiring a stale unactivated entry (reserving the recovery
    /// attempt immediately before any `.await`), or subscribe afresh.
    #[allow(clippy::too_many_arguments)]
    fn plan_entry_action(
        &mut self,
        epic: &str,
        now: Instant,
        activation_timeout: Duration,
        recovery_cooldown: Duration,
        capacity: usize,
        current_gen: u64,
        current_uncertain_epoch: u64,
        session_connected: bool,
    ) -> Result<EntryAction, AppError> {
        // Reap completed or panicked retirements across ALL EPICs so cancelled
        // callers rotating across EPICs cannot leak handles or spin.
        self.reap_finished_retirements(current_gen);

        // If a previous retirement failed on this session (e.g. stalled
        // unsubscribe dispatch), refuse to open an overlapping subscription
        // until the session is replaced or reopened.
        if self.blocked_epics.contains(epic) {
            return Err(AppError::WebSocketError(format!(
                "quote subscription for {epic} could not be retired cleanly on the current session"
            )));
        }

        // If a retirement is still in progress, let this caller wait on it
        // outside the lock instead of racing a duplicate subscription. If the
        // retirement already hit its deadline and is still draining the
        // unsubscribe in the background, fail fast without overlapping until
        // the delete completes (which transitions the outcome to `Completed`).
        if let Some(handle) = self.retiring.get(epic) {
            if *handle.done_rx.borrow() == RetirementOutcome::Failed {
                return Err(AppError::WebSocketError(format!(
                    "quote subscription retirement for {epic} is still draining on the current session"
                )));
            }
            return Ok(EntryAction::WaitRetirement(handle.done_rx.clone()));
        }

        // Drop a subscription whose task already exited (e.g. rejected by IG).
        if self
            .entries
            .get(epic)
            .is_some_and(|entry| entry.task.is_finished())
            && let Some(entry) = self.entries.remove(epic)
        {
            if entry.activated_gen.load(Ordering::Acquire) >= current_gen {
                self.recovery_attempts.remove(epic);
            }
            return Ok(EntryAction::Subscribe);
        }

        if let Some(entry) = self.entries.get_mut(epic) {
            if entry.entry_gen >= current_gen
                && entry.activated_gen.load(Ordering::Acquire) >= current_gen
            {
                self.recovery_attempts.remove(epic);
                entry.last_used = now;
                return Ok(EntryAction::Reuse(entry.latest.clone()));
            }

            // Never retire or burn recovery attempts while the transport is
            // disconnected: `lightstreamer-rs` is reconnecting and no `SUBOK`
            // can arrive until the connection is back.
            if !session_connected {
                entry.last_used = now;
                return Ok(EntryAction::Reuse(entry.latest.clone()));
            }

            // An entry created in an older session generation is pinned to that
            // generation so buffered old-generation events can never be
            // misattributed to `current_gen`. Retire it immediately on
            // reconnect without burning a recovery attempt so a fresh
            // `current_gen` subscription replaces it cleanly.
            if entry.entry_gen < current_gen {
                let old_entry = self.entries.remove(epic).ok_or_else(|| {
                    AppError::WebSocketError("missing quote subscription entry".to_string())
                })?;
                debug!(
                    epic,
                    entry_gen = old_entry.entry_gen,
                    current_gen,
                    "retiring stale-generation quote subscription after session replacement"
                );
                let (retire_tx, done_rx) = watch::channel(RetirementOutcome::Pending);
                return Ok(EntryAction::StartRetirement {
                    old_entry,
                    retire_tx,
                    done_rx,
                });
            }

            let elapsed = now.saturating_duration_since(entry.created_at);
            if elapsed < activation_timeout {
                entry.last_used = now;
                return Ok(EntryAction::Reuse(entry.latest.clone()));
            }

            // Entry never received `SUBOK` for `current_gen` within
            // `activation_timeout`: remove it and reserve the recovery attempt
            // BEFORE yielding so a cancelled caller cannot lose the retirement
            // or skip counting.
            let had_uncertain = current_uncertain_epoch > entry.created_uncertain_epoch;
            let old_entry = self.entries.remove(epic).ok_or_else(|| {
                AppError::WebSocketError("missing quote subscription entry".to_string())
            })?;

            let rec = self
                .recovery_attempts
                .entry(epic.to_string())
                .or_insert(RecoveryState {
                    attempts: 0,
                    cooldown_until: None,
                    last_updated: now,
                });
            rec.attempts += 1;
            rec.last_updated = now;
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
            } else {
                warn!(
                    epic,
                    attempt = count,
                    max_attempts = MAX_UNACTIVATED_RECOVERIES,
                    had_uncertain,
                    "retiring unactivated quote subscription before re-subscribing"
                );
            }
            let max_retained = capacity.saturating_mul(4).max(64);
            self.prune_recovery_attempts(now, max_retained);

            let (retire_tx, done_rx) = watch::channel(RetirementOutcome::Pending);
            return Ok(EntryAction::StartRetirement {
                old_entry,
                retire_tx,
                done_rx,
            });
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

        Ok(EntryAction::Subscribe)
    }
}

/// Spawns a detached retirement task under a single bounded deadline
/// (`deadline`) covering both explicit unsubscribe dispatch and waiting for
/// `old_entry.task` to observe `Unsubscribed`.
///
/// - If `unsubscribe_fn` itself cannot be queued before `deadline` (e.g.
///   Lightstreamer's bounded command queue is momentarily full), the old task
///   is aborted and [`RetirementOutcome::Failed`] is published so callers fail
///   fast without starting an overlapping subscription. The task then keeps
///   draining `unsubscribe_fn` in the background (until completion or
///   `shutdown`) and publishes [`RetirementOutcome::Completed`] once the delete
///   is queued, unblocking the EPIC automatically on the same session.
/// - Once `unsubscribe_fn` returns within `deadline`, the delete is already
///   ordered ahead of any subsequent `subscribe`; if `Unsubscribed` never
///   arrives (for example, the original `add` never reached IG so IG refuses
///   the delete via `SessionEvent::RequestRejected`), the old task is aborted
///   after the remaining budget and [`RetirementOutcome::Completed`] is
///   published so recovery proceeds immediately.
fn spawn_retirement_task<F, Fut>(
    mut old_entry: Entry,
    unsubscribe_fn: F,
    deadline: Duration,
    retire_tx: watch::Sender<RetirementOutcome>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()>
where
    F: FnOnce(Option<SubscriptionId>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let sub_id = old_entry.subscription_id;
        let end = tokio::time::Instant::now() + deadline;
        let mut unsub_fut = std::pin::pin!(unsubscribe_fn(sub_id));
        if tokio::time::timeout_at(end, &mut unsub_fut).await.is_err() {
            old_entry.task.abort();
            let _ = (&mut old_entry.task).await;
            let _ = retire_tx.send(RetirementOutcome::Failed);
            if *shutdown.borrow_and_update() {
                return;
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                () = &mut unsub_fut => {
                    let _ = retire_tx.send(RetirementOutcome::Completed);
                }
            }
            return;
        }
        if tokio::time::timeout_at(end, &mut old_entry.task)
            .await
            .is_err()
        {
            old_entry.task.abort();
            let _ = (&mut old_entry.task).await;
        }
        let _ = retire_tx.send(RetirementOutcome::Completed);
    })
}

/// Spawns the background task draining a single `PRICE:` subscription stream.
///
/// `entry_gen` is the immutable session generation at subscription creation
/// time so a paused worker draining buffered events from an older generation
/// can never tag them with a newer generation after `Continuity::Replaced`.
fn spawn_subscription_task<S>(
    name: String,
    mut updates: S,
    tx: watch::Sender<TaggedQuote>,
    activated_gen: Arc<AtomicU64>,
    entry_gen: u64,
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
                    activated_gen.store(entry_gen, Ordering::Release);
                    let streaming_update = StreamingUpdate::from(update.as_ref());
                    match StreamQuote::try_from_streaming_update(&name, &streaming_update) {
                        Ok(next) => {
                            if tx.send(Some((entry_gen, next))).is_err() {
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
                    activated_gen.store(entry_gen, Ordering::Release);
                    debug!(epic = %name, entry_gen, "quote subscription activated; awaiting fresh snapshot");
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

/// Outcome of a single wait step in [`wait_quote_with_reacquire`].
enum QuoteWaitStep {
    Quote(Result<TaggedQuote, watch::error::RecvError>),
    GenAdvanced(bool),
}

/// Waits for a quote for `epic` up to `wait`, transparently reacquiring the
/// subscription via `acquire` if `Continuity::Replaced` advances `session_gen`
/// while a lone caller is waiting.
async fn wait_quote_with_reacquire<F, Fut>(
    wait: Duration,
    mut acquire: F,
) -> Result<Option<StreamQuote>, AppError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<
            Output = Result<
                (
                    watch::Receiver<TaggedQuote>,
                    u64,
                    Arc<AtomicU64>,
                    watch::Receiver<u64>,
                ),
                AppError,
            >,
        >,
{
    let deadline = tokio::time::Instant::now() + wait;
    let mut is_reacquire = false;
    loop {
        let (mut latest, watched_gen, session_gen, mut gen_watch) = if is_reacquire {
            match tokio::time::timeout_at(deadline, acquire()).await {
                Ok(res) => res?,
                Err(_) => return Ok(None),
            }
        } else {
            is_reacquire = true;
            acquire().await?
        };
        let min_gen = session_gen.load(Ordering::Acquire);
        if let Some(quote) = current_quote_for_gen(&latest, min_gen) {
            return Ok(Some(quote));
        }
        let step = tokio::time::timeout_at(deadline, async {
            let wait_quote = latest.wait_for(|opt| {
                let required_gen = session_gen.load(Ordering::Acquire);
                opt.as_ref().is_some_and(|(g, _)| *g >= required_gen)
            });
            let wait_gen = gen_watch.wait_for(|&g| g > watched_gen);
            tokio::select! {
                biased;
                res = wait_gen => QuoteWaitStep::GenAdvanced(res.is_ok()),
                res = wait_quote => QuoteWaitStep::Quote(res.map(|v| v.clone())),
            }
        })
        .await;
        match step {
            Ok(QuoteWaitStep::Quote(Ok(val))) => {
                let required_gen = session_gen.load(Ordering::Acquire);
                if let Some((_, q)) = val.as_ref().filter(|(g, _)| *g >= required_gen) {
                    return Ok(Some(q.clone()));
                }
                // Generation advanced right as the quote arrived; reacquire
                // within the original deadline.
            }
            Ok(QuoteWaitStep::GenAdvanced(true)) => {
                // Session was replaced while waiting: loop to retire the old
                // generation stream and subscribe afresh within `deadline`.
            }
            Ok(QuoteWaitStep::Quote(Err(_))) => {
                if *gen_watch.borrow() > watched_gen {
                    continue;
                }
                if session_gen.load(Ordering::Acquire) > watched_gen
                    && matches!(
                        tokio::time::timeout_at(deadline, gen_watch.wait_for(|&g| g > watched_gen))
                            .await,
                        Ok(Ok(_))
                    )
                {
                    continue;
                }
                return Ok(None);
            }
            Ok(QuoteWaitStep::GenAdvanced(false)) | Err(_) => {
                return Ok(None);
            }
        }
    }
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
                    retiring: HashMap::new(),
                    blocked_epics: HashSet::new(),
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
        wait_quote_with_reacquire(wait, || self.subscription(epic)).await
    }

    /// The receiver of `epic`'s quotes, its session generation counter, and
    /// the generation-change watch receiver, subscribing when needed.
    async fn subscription(
        &self,
        epic: &str,
    ) -> Result<
        (
            watch::Receiver<TaggedQuote>,
            u64,
            Arc<AtomicU64>,
            watch::Receiver<u64>,
        ),
        AppError,
    > {
        loop {
            let mut wait_retirement = None;
            let result = {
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
                    for (_, handle) in guard.retiring.drain() {
                        handle.task.abort();
                    }
                    guard.blocked_epics.clear();
                    guard.recovery_attempts.clear();
                    if let State::Open(session) = std::mem::replace(&mut guard.session, State::Idle)
                    {
                        session.events.abort();
                    }
                    guard.next_session_id += 1;
                    let session_id = guard.next_session_id;
                    guard.session = State::Open(self.open_session(session_id).await?);
                }

                let (
                    current_gen,
                    watched_gen,
                    current_uncertain_epoch,
                    session_connected,
                    session_client,
                    gen_arc,
                    gen_watch,
                ) = match &guard.session {
                    State::Open(session) => (
                        session.session_gen.load(Ordering::Acquire),
                        *session.gen_watch.borrow(),
                        session.uncertain_epoch.load(Ordering::Acquire),
                        session.connected.load(Ordering::Acquire),
                        Arc::clone(&session.client),
                        Arc::clone(&session.session_gen),
                        session.gen_watch.clone(),
                    ),
                    _ => {
                        return Err(AppError::WebSocketError(
                            "streaming session not initialized".to_string(),
                        ));
                    }
                };

                let now = Instant::now();
                match guard.plan_entry_action(
                    epic,
                    now,
                    self.inner.activation_timeout,
                    self.inner.recovery_cooldown,
                    self.inner.capacity.get(),
                    current_gen,
                    current_uncertain_epoch,
                    session_connected,
                )? {
                    EntryAction::Reuse(rx) => Some((rx, watched_gen, gen_arc, gen_watch)),
                    EntryAction::WaitRetirement(done_rx) => {
                        wait_retirement = Some(done_rx);
                        None
                    }
                    EntryAction::StartRetirement {
                        old_entry,
                        retire_tx,
                        done_rx,
                    } => {
                        let epic_owned = epic.to_string();
                        let task = spawn_retirement_task(
                            old_entry,
                            move |sub_id| async move {
                                if let Some(id) = sub_id
                                    && let Err(e) = session_client.unsubscribe(id).await
                                {
                                    debug!(
                                        epic = %epic_owned,
                                        error = %e,
                                        "explicit unsubscribe during quote retirement returned error"
                                    );
                                }
                            },
                            RETIRE_UNSUB_GRACE,
                            retire_tx,
                            self.inner.shutdown_tx.subscribe(),
                        );
                        guard.retiring.insert(
                            epic.to_string(),
                            RetirementHandle {
                                issued_gen: current_gen,
                                done_rx: done_rx.clone(),
                                task,
                            },
                        );
                        wait_retirement = Some(done_rx);
                        None
                    }
                    EntryAction::Subscribe => {
                        let evicted = guard.evict_lru_to_make_room(
                            self.inner.capacity.get(),
                            now,
                            current_gen,
                        );
                        for entry in evicted {
                            entry.task.abort();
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
                        let adapter = std::env::var("IG_PRICING_ADAPTER")
                            .unwrap_or_else(|_| "Pricing".to_string());
                        let subscription = Subscription::new(
                            SubscriptionMode::Merge,
                            ItemGroup::from_items(vec![format!(
                                "PRICE:{}:{epic}",
                                session.account_id
                            )])?,
                            FieldSchema::from_fields(get_streaming_price_fields(&fields))?,
                        )
                        .with_data_adapter(adapter)
                        .with_snapshot(Snapshot::On);
                        let updates = session.client.subscribe(subscription).await?;
                        let subscription_id = Some(updates.id());

                        let (tx, rx) = watch::channel(None);
                        let activated_gen = Arc::new(AtomicU64::new(0));
                        let shutdown = self.inner.shutdown_tx.subscribe();
                        let task = spawn_subscription_task(
                            epic.to_string(),
                            updates,
                            tx,
                            Arc::clone(&activated_gen),
                            current_gen,
                            shutdown,
                        );
                        let created_at = Instant::now();
                        guard.entries.insert(
                            epic.to_string(),
                            Entry {
                                latest: rx.clone(),
                                task,
                                subscription_id,
                                last_used: created_at,
                                created_at,
                                activated_gen,
                                entry_gen: current_gen,
                                created_uncertain_epoch: current_uncertain_epoch,
                            },
                        );
                        debug!(
                            epic,
                            subscribed = guard.entries.len(),
                            "quote subscription added"
                        );
                        Some((rx, watched_gen, gen_arc, gen_watch))
                    }
                }
            };

            if let Some(pair) = result {
                return Ok(pair);
            }
            if let Some(mut done_rx) = wait_retirement {
                let outcome = done_rx
                    .wait_for(|&state| state != RetirementOutcome::Pending)
                    .await
                    .map(|val| *val);
                if matches!(outcome, Ok(RetirementOutcome::Failed)) {
                    return Err(AppError::WebSocketError(format!(
                        "timed out retiring stale quote subscription for {epic}"
                    )));
                }
            }
        }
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
        let session_gen = Arc::new(AtomicU64::new(1));
        let (gen_watch_tx, gen_watch) = watch::channel(1u64);
        let uncertain_epoch = Arc::new(AtomicU64::new(0));
        let events_connected = Arc::clone(&connected);
        let events_gen = Arc::clone(&session_gen);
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
                        let replaced = matches!(conn.continuity, Continuity::Replaced { .. });
                        // Advance session_gen BEFORE acquiring state.lock() so
                        // callers immediately reject stale quotes. Defer
                        // marking `events_connected` true until
                        // `on_session_connected` resets entry deadlines under
                        // `state.lock()`, so a lookup queued ahead of this
                        // handler cannot observe `connected == true` against a
                        // stale pre-outage `created_at`.
                        let current_gen = if replaced {
                            let new_gen = events_gen.fetch_add(1, Ordering::AcqRel) + 1;
                            warn!(
                                continuity = ?conn.continuity,
                                session_gen = new_gen,
                                "quote streaming session replaced; advancing session generation"
                            );
                            new_gen
                        } else {
                            let cur = events_gen.load(Ordering::Acquire);
                            debug!(
                                continuity = ?conn.continuity,
                                session_gen = cur,
                                "quote streaming session connected"
                            );
                            cur
                        };
                        if let Some(inner) = inner_weak.upgrade() {
                            let mut guard = inner.state.lock().await;
                            let is_current = matches!(
                                &guard.session,
                                State::Open(s) if s.id == session_id
                            );
                            if is_current {
                                let epoch = events_uncertain.load(Ordering::Acquire);
                                guard.on_session_connected(
                                    current_gen,
                                    replaced,
                                    Instant::now(),
                                    epoch,
                                );
                                events_connected.store(true, Ordering::Release);
                                if replaced {
                                    let _ = gen_watch_tx.send(current_gen);
                                }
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
            client: Arc::new(client),
            account_id: ws_info.account_id.clone(),
            events,
            alive,
            connected,
            session_gen,
            gen_watch,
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
        let (drained_entries, drained_retiring, open_session) = {
            let mut guard = self.inner.state.lock().await;
            let drained: Vec<Entry> = guard.entries.drain().map(|(_, entry)| entry).collect();
            let retiring: Vec<RetirementHandle> =
                guard.retiring.drain().map(|(_, handle)| handle).collect();
            guard.blocked_epics.clear();
            guard.recovery_attempts.clear();
            let session = match std::mem::replace(&mut guard.session, State::Closed) {
                State::Open(session) => Some(session),
                State::Idle | State::Closed => None,
            };
            (drained, retiring, session)
        };

        for mut entry in drained_entries {
            if tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, &mut entry.task)
                .await
                .is_err()
            {
                entry.task.abort();
                let _ = (&mut entry.task).await;
            }
        }
        for mut handle in drained_retiring {
            if tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, &mut handle.task)
                .await
                .is_err()
            {
                handle.task.abort();
                let _ = handle.task.await;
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
            if let Ok(client) = Arc::try_unwrap(session.client) {
                match client.disconnect().await {
                    Ok(()) | Err(lightstreamer_rs::Error::Disconnected) => {
                        info!("quote streaming session closed");
                    }
                    Err(e) => {
                        error!(error = %e, "quote streaming session did not close cleanly");
                        return Err(AppError::from(e));
                    }
                }
            } else {
                info!("quote streaming session closed");
            }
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

        // 3) An unlisted dealing flag keeps the prices and IG's text.
        let new_flag = make_update(&[
            ("BIDPRICE1", Some("100.5")),
            ("DLG_FLAG", Some("UNKNOWN_FLAG")),
        ]);
        let q = StreamQuote::try_from_streaming_update("IX.D.FTSE.DAILY.IP", &new_flag)
            .expect("unlisted flag");
        assert_eq!(q.bid, Some(100.5));
        assert_eq!(q.dealing_flag.as_deref(), Some("UNKNOWN_FLAG"));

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
            let (_tx, rx) = watch::channel(None);
            let now = Instant::now();
            guard.entries.insert(
                "IX.D.FTSE.DAILY.IP".to_string(),
                Entry {
                    latest: rx,
                    task,
                    subscription_id: None,
                    last_used: now,
                    created_at: now,
                    activated_gen: Arc::new(AtomicU64::new(0)),
                    entry_gen: 1,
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

    fn new_test_state() -> StreamerState {
        StreamerState {
            session: State::Idle,
            entries: HashMap::new(),
            retiring: HashMap::new(),
            blocked_epics: HashSet::new(),
            recovery_attempts: HashMap::new(),
            next_session_id: 1,
        }
    }

    fn insert_mock_entry(
        state: &mut StreamerState,
        epic: &str,
        created_at: Instant,
        created_uncertain_epoch: u64,
        entry_gen: u64,
        shutdown: watch::Receiver<bool>,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<SubscriptionEvent>,
        Arc<AtomicU64>,
        Arc<AtomicBool>,
    ) {
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let stream = DropProbeStream {
            rx: event_rx,
            dropped: Arc::clone(&dropped),
        };
        let (quote_tx, quote_rx) = watch::channel(None);
        let activated_gen = Arc::new(AtomicU64::new(0));
        let task = spawn_subscription_task(
            epic.to_string(),
            stream,
            quote_tx,
            Arc::clone(&activated_gen),
            entry_gen,
            shutdown,
        );
        state.entries.insert(
            epic.to_string(),
            Entry {
                latest: quote_rx,
                task,
                subscription_id: None,
                last_used: created_at,
                created_at,
                activated_gen: Arc::clone(&activated_gen),
                entry_gen,
                created_uncertain_epoch,
            },
        );
        (event_tx, activated_gen, dropped)
    }

    /// Drives `plan_entry_action` + synchronous retirement for tests that do
    /// not need a custom delayed unsubscribe barrier.
    #[allow(clippy::too_many_arguments)]
    async fn resolve_for_test(
        state: &mut StreamerState,
        epic: &str,
        now: Instant,
        timeout: Duration,
        cooldown: Duration,
        capacity: usize,
        current_gen: u64,
        uncertain_epoch: u64,
        session_connected: bool,
    ) -> Result<Option<watch::Receiver<TaggedQuote>>, AppError> {
        loop {
            match state.plan_entry_action(
                epic,
                now,
                timeout,
                cooldown,
                capacity,
                current_gen,
                uncertain_epoch,
                session_connected,
            )? {
                EntryAction::Reuse(rx) => return Ok(Some(rx)),
                EntryAction::Subscribe => return Ok(None),
                EntryAction::WaitRetirement(mut done_rx) => {
                    let outcome = done_rx
                        .wait_for(|&s| s != RetirementOutcome::Pending)
                        .await
                        .map(|v| *v);
                    if matches!(outcome, Ok(RetirementOutcome::Failed)) {
                        return Err(AppError::WebSocketError("retirement timed out".to_string()));
                    }
                }
                EntryAction::StartRetirement {
                    mut old_entry,
                    retire_tx,
                    mut done_rx,
                } => {
                    old_entry.task.abort();
                    let _ = (&mut old_entry.task).await;
                    let _ = retire_tx.send(RetirementOutcome::Completed);
                    let _ = done_rx.wait_for(|&s| s != RetirementOutcome::Pending).await;
                }
            }
        }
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
        let mut state = new_test_state();

        let base = Instant::now();
        let (_tx0, _act0, dropped0) =
            insert_mock_entry(&mut state, epic, base, 0, 1, shutdown_tx.subscribe());

        // While the transport is disconnected, never retire or count attempts
        // even past `activation_timeout`.
        let while_down = resolve_for_test(
            &mut state,
            epic,
            base + timeout * 5,
            timeout,
            cooldown,
            4,
            1,
            1,
            false,
        )
        .await
        .expect("disconnected transport must not fail or count attempts");
        assert!(while_down.is_some());
        assert!(!dropped0.load(Ordering::SeqCst));
        assert!(state.recovery_attempts.is_empty());

        // Non-replaced Connected after an outage restarts `created_at` for
        // unactivated entries so they get a fresh activation window, while
        // preserving `recovery_attempts` on the same session.
        let t_reconnect = base + timeout * 5;
        state.on_session_connected(1, false, t_reconnect, 1);
        let after_reconnect = resolve_for_test(
            &mut state,
            epic,
            t_reconnect + Duration::from_secs(1),
            timeout,
            cooldown,
            4,
            1,
            1,
            true,
        )
        .await
        .expect("fresh grace window after reconnect");
        assert!(after_reconnect.is_some());
        assert!(!dropped0.load(Ordering::SeqCst));

        // After `activation_timeout` with no activation, the old stream must be
        // dropped before replacement.
        let replaced = resolve_for_test(
            &mut state,
            epic,
            t_reconnect + timeout,
            timeout,
            cooldown,
            4,
            1,
            1,
            true,
        )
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
            let t = t_reconnect + timeout * attempt;
            let (_tx, _act, dropped) =
                insert_mock_entry(&mut state, epic, t, 1, 1, shutdown_tx.subscribe());
            let res = resolve_for_test(
                &mut state,
                epic,
                t + timeout,
                timeout,
                cooldown,
                4,
                1,
                2,
                true,
            )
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
        let t_final = t_reconnect + timeout * (MAX_UNACTIVATED_RECOVERIES + 1);
        let (_tx_last, _act_last, dropped_last) =
            insert_mock_entry(&mut state, epic, t_final, 2, 1, shutdown_tx.subscribe());
        let err = resolve_for_test(
            &mut state,
            epic,
            t_final + timeout,
            timeout,
            cooldown,
            4,
            1,
            3,
            true,
        )
        .await
        .expect_err("exceeding recovery cap must return an error");
        assert!(matches!(err, AppError::WebSocketError(_)));
        assert!(
            dropped_last.load(Ordering::SeqCst),
            "retired entry stream must be dropped even when recovery cap is exceeded"
        );

        let err_during_cooldown = resolve_for_test(
            &mut state,
            epic,
            t_final + timeout + Duration::from_secs(5),
            timeout,
            cooldown,
            4,
            1,
            3,
            true,
        )
        .await
        .expect_err("subsequent calls during cooldown must stay bounded");
        assert!(matches!(err_during_cooldown, AppError::WebSocketError(_)));

        // Non-replaced reconnect (Preserved/Recovered) retains the same
        // session and must NOT reset `recovery_attempts` or bypass cooldown.
        state.on_session_connected(1, false, t_final + timeout + Duration::from_secs(6), 3);
        let still_in_cooldown = resolve_for_test(
            &mut state,
            epic,
            t_final + timeout + Duration::from_secs(6),
            timeout,
            cooldown,
            4,
            1,
            3,
            true,
        )
        .await
        .expect_err("Preserved/Recovered reconnect must not bypass recovery cooldown");
        assert!(matches!(still_in_cooldown, AppError::WebSocketError(_)));

        // Once the cooldown elapses, a fresh subscription attempt is allowed.
        let after_cooldown = resolve_for_test(
            &mut state,
            epic,
            t_final + timeout + cooldown,
            timeout,
            cooldown,
            4,
            1,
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
    /// for the current generation so recovery never retires or duplicates it.
    #[tokio::test]
    async fn test_delayed_subok_prevents_recovery_and_avoids_duplication() {
        let epic = "IX.D.FTSE.DAILY.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = new_test_state();
        let base = Instant::now();
        state.recovery_attempts.insert(
            epic.to_string(),
            RecoveryState {
                attempts: 2,
                cooldown_until: None,
                last_updated: base,
            },
        );

        let (event_tx, activated_gen, dropped) =
            insert_mock_entry(&mut state, epic, base, 0, 1, shutdown_tx.subscribe());

        // Deliver a delayed SUBOK after an uncertain outcome.
        event_tx
            .send(SubscriptionEvent::Activated {
                item_count: 1,
                field_count: 4,
                command_fields: None,
            })
            .expect("send delayed Activated");

        tokio::time::timeout(Duration::from_secs(1), async {
            while activated_gen.load(Ordering::Acquire) < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("subscription task must observe delayed SUBOK");

        // Even well past `activation_timeout` with an advanced uncertain epoch,
        // the healthy subscription must be kept (never retired or duplicated)
        // and its prior recovery counter cleared.
        let kept = resolve_for_test(
            &mut state,
            epic,
            base + timeout * 3,
            timeout,
            cooldown,
            4,
            1,
            5,
            true,
        )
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

        shutdown_tx.send_replace(true);
        if let Some(mut entry) = state.entries.remove(epic) {
            let _ = (&mut entry.task).await;
        }
    }

    /// Regression for #157: when `lightstreamer-rs` replaces a session
    /// (`Continuity::Replaced`):
    /// 1) Advancing `session_gen` immediately rejects stale gen-1 quotes
    ///    without yielding to the subscription worker.
    /// 2) If no second `SUBOK` arrives for gen 2, recovery retires the entry.
    /// 3) If gen-2 `SUBOK` + snapshot arrive while `state.lock()` is held, a
    ///    delayed `on_session_connected` does NOT clobber them or trigger
    ///    another subscription.
    #[tokio::test]
    async fn test_replaced_session_generation_rejects_stale_quotes_and_preserves_fresh_snapshot() {
        let epic = "IX.D.NASDAQ.IFD.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let session_gen = Arc::new(AtomicU64::new(1));
        let base = Instant::now();

        // Part 1: immediate read after replacement without yielding rejects
        // gen-1 quote, and fresh gen-2 quote is accepted.
        let (q_tx, q_rx) = watch::channel::<TaggedQuote>(Some((
            1,
            StreamQuote {
                epic: epic.to_string(),
                bid: Some(20_000.0),
                offer: Some(20_002.0),
                dealing_flag: Some("DEAL".to_string()),
                timestamp: Some(1_797_000_000_000),
                received_at: Utc::now(),
            },
        )));
        assert!(current_quote_for_gen(&q_rx, 1).is_some());
        let gen2 = session_gen.fetch_add(1, Ordering::AcqRel) + 1;
        assert_eq!(gen2, 2);
        // No yield to worker: gen-1 quote is rejected immediately!
        assert!(
            current_quote_for_gen(&q_rx, gen2).is_none(),
            "stale gen-1 quote must be rejected immediately after session replacement"
        );
        // Gen-2 snapshot is accepted.
        let _ = q_tx.send(Some((
            gen2,
            StreamQuote {
                epic: epic.to_string(),
                bid: Some(20_100.0),
                offer: Some(20_102.0),
                dealing_flag: Some("DEAL".to_string()),
                timestamp: Some(1_797_000_001_000),
                received_at: Utc::now(),
            },
        )));
        assert_eq!(
            current_quote_for_gen(&q_rx, gen2).and_then(|q| q.bid),
            Some(20_100.0)
        );

        // Part 2: fresh gen-2 SUBOK arrives while state lock is held; delayed
        // `on_session_connected(2, true, ...)` must NOT clobber it or
        // re-subscribe.
        let state_mutex = Arc::new(Mutex::new(new_test_state()));
        let (event_tx_fresh, activated_fresh, dropped_fresh) = {
            let mut guard = state_mutex.lock().await;
            let (ev, act, drp) =
                insert_mock_entry(&mut guard, epic, base, 0, gen2, shutdown_tx.subscribe());
            // Hold `guard` while gen-2 SUBOK is processed by the independent
            // subscription task!
            ev.send(SubscriptionEvent::Activated {
                item_count: 1,
                field_count: 4,
                command_fields: None,
            })
            .expect("send gen-2 Activated while state lock held");
            tokio::time::timeout(Duration::from_secs(1), async {
                while act.load(Ordering::Acquire) < gen2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("subscription task activates for gen 2 while state lock held");
            (ev, act, drp)
        };

        // Now delayed `on_session_connected` runs after acquiring `state.lock()`.
        let t_replace = base + timeout * 2;
        {
            let mut guard = state_mutex.lock().await;
            guard.on_session_connected(gen2, true, t_replace, 1);
            assert_eq!(
                activated_fresh.load(Ordering::Acquire),
                gen2,
                "delayed on_session_connected must not clobber fresh gen-2 activation"
            );
            let kept = resolve_for_test(
                &mut guard,
                epic,
                t_replace + timeout * 3,
                timeout,
                cooldown,
                4,
                gen2,
                1,
                true,
            )
            .await
            .expect("fresh gen-2 entry survives delayed reset");
            assert!(kept.is_some());
            assert!(!dropped_fresh.load(Ordering::SeqCst));
        }

        // Part 3: when `Continuity::Replaced` advances to `gen3`, a paused
        // gen-2 worker draining a buffered old `Activated` event stays pinned
        // to `gen2` (`activated_gen == 2 < 3`) and is retired immediately on
        // reconnect without burning a `recovery_attempts` slot.
        let gen3 = session_gen.fetch_add(1, Ordering::AcqRel) + 1;
        event_tx_fresh
            .send(SubscriptionEvent::Activated {
                item_count: 1,
                field_count: 4,
                command_fields: None,
            })
            .expect("send buffered gen-2 Activated after gen3");
        tokio::task::yield_now().await;
        assert_eq!(
            activated_fresh.load(Ordering::Acquire),
            gen2,
            "pinned gen-2 worker must never tag buffered events with gen3"
        );
        drop(event_tx_fresh);

        let t_replace3 = t_replace + timeout * 4;
        {
            let mut guard = state_mutex.lock().await;
            guard.on_session_connected(gen3, true, t_replace3, 2);
            let retired = resolve_for_test(
                &mut guard,
                epic,
                t_replace3 + Duration::from_millis(10),
                timeout,
                cooldown,
                4,
                gen3,
                2,
                true,
            )
            .await
            .expect("stale gen-2 entry retires immediately after session replacement");
            assert!(retired.is_none());
            assert!(dropped_fresh.load(Ordering::SeqCst));
            assert!(
                !guard.recovery_attempts.contains_key(epic),
                "retiring a stale-generation entry on session replacement must not burn recovery_attempts"
            );
        }
    }

    /// Regression for #157: because the subscription task is the sole owner of
    /// `watch::Sender`, a `Rejected` event immediately closes the channel so a
    /// pending `quote()` waiter returns without waiting for its full timeout.
    #[tokio::test]
    async fn test_rejected_subscription_wakes_pending_quote_immediately() {
        let epic = "IX.D.REJECTED.IP";
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = new_test_state();
        let base = Instant::now();

        let (event_tx, _activated, _dropped) =
            insert_mock_entry(&mut state, epic, base, 0, 1, shutdown_tx.subscribe());
        let mut latest = state
            .entries
            .get(epic)
            .expect("entry present")
            .latest
            .clone();

        event_tx
            .send(SubscriptionEvent::Rejected(
                lightstreamer_rs::ServerError::new(21, "invalid group"),
            ))
            .expect("send Rejected");

        let res = tokio::time::timeout(
            Duration::from_millis(200),
            latest.wait_for(|opt| opt.is_some()),
        )
        .await
        .expect("Rejected must wake pending quote immediately without timing out");
        assert!(
            res.is_err(),
            "channel must close when subscription is rejected"
        );
    }

    /// Regression for #157: retirement dispatches explicit unsubscribe BEFORE
    /// any replacement subscribe runs, and aborting the first caller while
    /// retirement is paused still forces a second caller to wait for retirement
    /// to finish and preserves the reserved recovery attempt.
    #[tokio::test]
    async fn test_retirement_orders_unsubscribe_before_subscribe_and_survives_cancelled_caller() {
        let epic = "IX.D.ORDER.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let state = Arc::new(Mutex::new(new_test_state()));
        let base = Instant::now();

        let (event_tx, _activated, _dropped) = {
            let mut guard = state.lock().await;
            insert_mock_entry(&mut guard, epic, base, 0, 1, shutdown_tx.subscribe())
        };

        let command_log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let release_unsub = Arc::new(tokio::sync::Notify::new());

        // Caller #1 triggers retirement with a delayed unsubscribe barrier and
        // is aborted while retirement is paused.
        let s1 = Arc::clone(&state);
        let log1 = Arc::clone(&command_log);
        let release1 = Arc::clone(&release_unsub);
        let ev1 = event_tx.clone();
        let sd1 = shutdown_tx.subscribe();
        let h1 = tokio::spawn(async move {
            let done_rx = {
                let mut guard = s1.lock().await;
                match guard
                    .plan_entry_action(epic, base + timeout, timeout, cooldown, 4, 1, 1, true)
                    .expect("plan retirement")
                {
                    EntryAction::StartRetirement {
                        old_entry,
                        retire_tx,
                        done_rx,
                    } => {
                        let task = spawn_retirement_task(
                            old_entry,
                            move |_sub_id| async move {
                                release1.notified().await;
                                log1.lock().expect("log").push("unsubscribe");
                                let _ = ev1.send(SubscriptionEvent::Unsubscribed);
                            },
                            Duration::from_secs(2),
                            retire_tx,
                            sd1,
                        );
                        guard.retiring.insert(
                            epic.to_string(),
                            RetirementHandle {
                                issued_gen: 1,
                                done_rx: done_rx.clone(),
                                task,
                            },
                        );
                        done_rx
                    }
                    _ => panic!("expected StartRetirement"),
                }
            };
            let mut done_rx = done_rx;
            let _ = done_rx.wait_for(|&s| s != RetirementOutcome::Pending).await;
        });

        // Wait until retirement is registered and paused, then abort caller #1.
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if state.lock().await.retiring.contains_key(epic) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("retirement registered");
        h1.abort();
        let _ = h1.await;

        assert_eq!(
            state
                .lock()
                .await
                .recovery_attempts
                .get(epic)
                .map(|r| r.attempts),
            Some(1)
        );

        // Caller #2 must wait on the in-flight retirement before subscribing.
        let s2 = Arc::clone(&state);
        let log2 = Arc::clone(&command_log);
        let mut h2 = tokio::spawn(async move {
            loop {
                let action = {
                    let mut guard = s2.lock().await;
                    guard
                        .plan_entry_action(epic, base + timeout, timeout, cooldown, 4, 1, 1, true)
                        .expect("caller 2 plan")
                };
                match action {
                    EntryAction::WaitRetirement(mut done_rx) => {
                        let _ = done_rx.wait_for(|&s| s != RetirementOutcome::Pending).await;
                    }
                    EntryAction::Subscribe => {
                        log2.lock().expect("log").push("subscribe");
                        break;
                    }
                    _ => panic!("unexpected action for caller 2"),
                }
            }
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut h2)
                .await
                .is_err(),
            "caller 2 must wait while retirement is paused even after caller 1 aborted"
        );

        release_unsub.notify_one();
        tokio::time::timeout(Duration::from_secs(2), h2)
            .await
            .expect("caller 2 completes after retirement")
            .expect("caller 2 joined");

        assert_eq!(
            *command_log.lock().expect("log"),
            vec!["unsubscribe", "subscribe"],
            "unsubscribe must complete before replacement subscribe is dispatched"
        );
    }

    /// Regression for #157: a stalled unsubscribe dispatch (never resolves)
    /// hits the single retirement deadline, aborts the old task, and surfaces
    /// `RetirementOutcome::Failed` so no overlapping subscription is started.
    #[tokio::test]
    async fn test_stalled_unsubscribe_hits_single_deadline_and_fails_without_overlap() {
        let epic = "IX.D.STALLED.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = new_test_state();
        let base = Instant::now();

        let (_ev, _act, dropped) =
            insert_mock_entry(&mut state, epic, base, 0, 1, shutdown_tx.subscribe());

        let action = state
            .plan_entry_action(epic, base + timeout, timeout, cooldown, 4, 1, 1, true)
            .expect("plan retirement");
        let EntryAction::StartRetirement {
            old_entry,
            retire_tx,
            mut done_rx,
        } = action
        else {
            panic!("expected StartRetirement");
        };

        let release_unsub = Arc::new(tokio::sync::Notify::new());
        let release_clone = Arc::clone(&release_unsub);
        let task = spawn_retirement_task(
            old_entry,
            move |_sub_id| async move {
                release_clone.notified().await;
            },
            Duration::from_millis(40),
            retire_tx,
            shutdown_tx.subscribe(),
        );
        state.retiring.insert(
            epic.to_string(),
            RetirementHandle {
                issued_gen: 1,
                done_rx: done_rx.clone(),
                task,
            },
        );

        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            done_rx.wait_for(|&s| s != RetirementOutcome::Pending),
        )
        .await
        .expect("single deadline must bound stalled unsubscribe dispatch")
        .expect("retire_tx open");
        assert_eq!(*outcome, RetirementOutcome::Failed);
        drop(outcome);
        assert!(
            dropped.load(Ordering::SeqCst),
            "old subscription stream must be aborted on retirement timeout"
        );

        // While the background unsubscribe is still draining, subsequent
        // lookups on the same session fail fast without starting an
        // overlapping subscription.
        let draining_err = state
            .plan_entry_action(epic, base + timeout, timeout, cooldown, 4, 1, 1, true)
            .err()
            .expect("EPIC must stay blocked while unsubscribe is still draining");
        assert!(matches!(draining_err, AppError::WebSocketError(_)));

        // Non-replaced reconnect (Preserved/Recovered) keeps the draining
        // retirement blocking the EPIC.
        state.on_session_connected(1, false, base + timeout * 2, 1);
        let still_draining = state
            .plan_entry_action(epic, base + timeout * 2, timeout, cooldown, 4, 1, 1, true)
            .err()
            .expect("Preserved/Recovered reconnect must not unblock draining retirement");
        assert!(matches!(still_draining, AppError::WebSocketError(_)));

        // Once the stalled unsubscribe finally queues in the background, the
        // retirement flips to `Completed` and the EPIC automatically unblocks
        // on the SAME session without waiting for a session replacement.
        release_unsub.notify_one();
        let completed = tokio::time::timeout(
            Duration::from_millis(300),
            done_rx.wait_for(|&s| s == RetirementOutcome::Completed),
        )
        .await
        .expect("late-completing unsubscribe must transition retirement to Completed")
        .expect("retire_tx open");
        assert_eq!(*completed, RetirementOutcome::Completed);
        drop(completed);

        let unblocked = state
            .plan_entry_action(epic, base + timeout * 2, timeout, cooldown, 4, 1, 1, true)
            .expect("late-completing unsubscribe must unblock EPIC on the same session");
        assert!(matches!(unblocked, EntryAction::Subscribe));
        assert!(state.retiring.is_empty());
        assert!(state.blocked_epics.is_empty());

        // Also verify that a permanently stalled retirement is aborted and
        // unblocked immediately when `Continuity::Replaced` replaces the
        // session.
        let epic2 = "IX.D.STALLED2.IP";
        let (_ev2, _act2, _dropped2) =
            insert_mock_entry(&mut state, epic2, base, 0, 1, shutdown_tx.subscribe());
        let EntryAction::StartRetirement {
            old_entry: old2,
            retire_tx: tx2,
            done_rx: mut done_rx2,
        } = state
            .plan_entry_action(epic2, base + timeout, timeout, cooldown, 4, 1, 1, true)
            .expect("plan retirement 2")
        else {
            panic!("expected StartRetirement");
        };
        let task2 = spawn_retirement_task(
            old2,
            |_sub_id| std::future::pending::<()>(),
            Duration::from_millis(20),
            tx2,
            shutdown_tx.subscribe(),
        );
        state.retiring.insert(
            epic2.to_string(),
            RetirementHandle {
                issued_gen: 1,
                done_rx: done_rx2.clone(),
                task: task2,
            },
        );
        let _ = tokio::time::timeout(
            Duration::from_millis(300),
            done_rx2.wait_for(|&s| s == RetirementOutcome::Failed),
        )
        .await
        .expect("second retirement hits deadline");
        // Replace session BEFORE any cleanup/lookup runs: the obsolete gen-1
        // retirement (whether still draining or already exited) must be dropped
        // and must NOT block `epic2` on gen 2.
        state.on_session_connected(2, true, base + timeout * 3, 1);
        assert!(state.retiring.is_empty());
        assert!(state.blocked_epics.is_empty());
        let replaced_unblocked = state
            .plan_entry_action(epic2, base + timeout * 3, timeout, cooldown, 4, 2, 1, true)
            .expect("replaced session must abort and unblock permanently stalled retirement");
        assert!(matches!(replaced_unblocked, EntryAction::Subscribe));

        // Even if `reap_finished_retirements(2)` encounters a gen-1 Failed
        // handle directly (before `on_session_connected` ran), `issued_gen < 2`
        // ignores the obsolete failure and never blocks the EPIC on gen 2.
        let (old_tx, old_rx) = watch::channel(RetirementOutcome::Failed);
        drop(old_tx);
        let exited = tokio::spawn(async {});
        let _ = tokio::time::sleep(Duration::from_millis(10)).await;
        state.retiring.insert(
            epic2.to_string(),
            RetirementHandle {
                issued_gen: 1,
                done_rx: old_rx,
                task: exited,
            },
        );
        let next_gen_action = state
            .plan_entry_action(epic2, base + timeout * 3, timeout, cooldown, 4, 2, 1, true)
            .expect("obsolete gen-1 failure must never block gen-2 lookup");
        assert!(matches!(next_gen_action, EntryAction::Subscribe));
        assert!(!state.blocked_epics.contains(epic2));
    }

    /// Regression for #157: reaping checks `task.is_finished()` BEFORE reading
    /// `done_rx` so a retirement task that publishes `Completed` and exits
    /// right as cleanup runs is never misclassified as `Pending` + finished.
    #[tokio::test]
    async fn test_reap_completed_retirement_racing_cleanup_never_blocks_epic() {
        let epic = "IX.D.RACE.REAP.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let mut state = new_test_state();
        let base = Instant::now();

        for _ in 0..32 {
            let (tx, rx) = watch::channel(RetirementOutcome::Pending);
            let task = tokio::spawn(async move {
                let _ = tx.send(RetirementOutcome::Completed);
            });
            state.retiring.insert(
                epic.to_string(),
                RetirementHandle {
                    issued_gen: 1,
                    done_rx: rx,
                    task,
                },
            );
            // Yield/spin until reaped, racing completion against cleanup.
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    state.reap_finished_retirements(1);
                    if !state.retiring.contains_key(epic) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("completed retirement reaped promptly");
            assert!(
                !state.blocked_epics.contains(epic),
                "completed retirement racing cleanup must never block the EPIC"
            );
            let next = state
                .plan_entry_action(epic, base + timeout, timeout, cooldown, 4, 1, 1, true)
                .expect("EPIC stays unblocked");
            assert!(matches!(next, EntryAction::Subscribe));
        }
    }

    /// Regression for #157: a single pending `quote()` caller waiting on a
    /// gen-1 receiver across `Continuity::Replaced` (with NO second caller)
    /// wakes up on `gen_watch`, reacquires a fresh gen-2 subscription within
    /// its original deadline, and receives the gen-2 snapshot.
    #[tokio::test]
    async fn test_lone_pending_quote_reacquires_and_receives_snapshot_across_session_replacement() {
        let epic = "IX.D.LONE.REPLACE.IP";
        let session_gen = Arc::new(AtomicU64::new(1));
        let (gen_watch_tx, gen_watch_rx) = watch::channel(1u64);
        let (q1_tx, q1_rx) = watch::channel::<TaggedQuote>(None);
        let (q2_tx, q2_rx) = watch::channel::<TaggedQuote>(None);
        let acquire_calls = Arc::new(AtomicU64::new(0));

        let gen_for_caller = Arc::clone(&session_gen);
        let calls_for_caller = Arc::clone(&acquire_calls);
        let gen_watch_for_caller = gen_watch_rx.clone();
        let caller = tokio::spawn(async move {
            wait_quote_with_reacquire(Duration::from_secs(2), move || {
                let gen_arc = Arc::clone(&gen_for_caller);
                let gw = gen_watch_for_caller.clone();
                let call_idx = calls_for_caller.fetch_add(1, Ordering::SeqCst);
                let (rx, entry_gen) = if call_idx == 0 {
                    (q1_rx.clone(), 1)
                } else {
                    (q2_rx.clone(), 2)
                };
                async move { Ok((rx, entry_gen, gen_arc, gw)) }
            })
            .await
        });

        // Wait until the lone caller has acquired the gen-1 receiver and is
        // parked waiting for a quote.
        tokio::time::timeout(Duration::from_secs(1), async {
            while acquire_calls.load(Ordering::SeqCst) < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("lone caller acquired gen-1 receiver");

        // Simulate `Continuity::Replaced`: advance `session_gen` to 2, notify
        // `gen_watch_tx`, and send a stale gen-1 quote on `q1_tx` plus a fresh
        // gen-2 snapshot on `q2_tx` — with NO second caller.
        let gen2 = session_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = q1_tx.send(Some((
            1,
            StreamQuote {
                epic: epic.to_string(),
                bid: Some(100.0),
                offer: Some(101.0),
                dealing_flag: Some("DEAL".to_string()),
                timestamp: Some(1),
                received_at: Utc::now(),
            },
        )));
        let _ = gen_watch_tx.send(gen2);
        let _ = q2_tx.send(Some((
            gen2,
            StreamQuote {
                epic: epic.to_string(),
                bid: Some(200.0),
                offer: Some(201.0),
                dealing_flag: Some("DEAL".to_string()),
                timestamp: Some(2),
                received_at: Utc::now(),
            },
        )));

        let quote = tokio::time::timeout(Duration::from_secs(1), caller)
            .await
            .expect("lone caller finishes well within original deadline")
            .expect("caller task joined")
            .expect("quote succeeded")
            .expect("fresh gen-2 snapshot received");
        assert_eq!(quote.bid, Some(200.0));
        assert_eq!(
            acquire_calls.load(Ordering::SeqCst),
            2,
            "lone caller must reacquire subscription after session replacement"
        );

        // Part 2: when the old quote sender closes simultaneously with a
        // generation bump (both select branches ready), 100/100 trials must
        // reacquire and return the replacement snapshot instead of `None`.
        for _ in 0..100 {
            let s_gen = Arc::new(AtomicU64::new(1));
            let (gw_tx, gw_rx) = watch::channel(1u64);
            let (old_tx, old_rx) = watch::channel::<TaggedQuote>(None);
            let (new_tx, new_rx) = watch::channel::<TaggedQuote>(Some((
                2,
                StreamQuote {
                    epic: epic.to_string(),
                    bid: Some(250.0),
                    offer: Some(251.0),
                    dealing_flag: Some("DEAL".to_string()),
                    timestamp: Some(3),
                    received_at: Utc::now(),
                },
            )));
            let calls = Arc::new(AtomicU64::new(0));
            let g_c = Arc::clone(&s_gen);
            let c_c = Arc::clone(&calls);
            let gw_c = gw_rx.clone();
            let h = tokio::spawn(async move {
                wait_quote_with_reacquire(Duration::from_secs(1), move || {
                    let g = Arc::clone(&g_c);
                    let gw = gw_c.clone();
                    let idx = c_c.fetch_add(1, Ordering::SeqCst);
                    let (rx, entry_gen) = if idx == 0 {
                        (old_rx.clone(), 1)
                    } else {
                        (new_rx.clone(), 2)
                    };
                    async move { Ok((rx, entry_gen, g, gw)) }
                })
                .await
            });
            tokio::time::timeout(Duration::from_secs(1), async {
                while calls.load(Ordering::SeqCst) < 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("acquired old rx");

            // Advance generation AND drop old sender before polling waiter.
            s_gen.store(2, Ordering::Release);
            let _ = gw_tx.send(2);
            drop(old_tx);

            let got = tokio::time::timeout(Duration::from_secs(1), h)
                .await
                .expect("waiter finished")
                .expect("joined")
                .expect("ok")
                .expect("must reacquire and return replacement quote instead of None");
            assert_eq!(got.bid, Some(250.0));
            drop(new_tx);
        }

        // Part 3: a stalled second `acquire` after generation replacement is
        // bounded by the original `wait` deadline (10 ms) and returns `Ok(None)`
        // well before an 80 ms outer timeout.
        let s_gen3 = Arc::new(AtomicU64::new(1));
        let (gw_tx3, gw_rx3) = watch::channel(1u64);
        let (_q_tx3, q_rx3) = watch::channel::<TaggedQuote>(None);
        let calls3 = Arc::new(AtomicU64::new(0));
        let g3 = Arc::clone(&s_gen3);
        let c3 = Arc::clone(&calls3);
        let stalled_res = tokio::time::timeout(Duration::from_millis(80), async move {
            let gw_trigger = gw_tx3;
            let gen_trigger = Arc::clone(&g3);
            let calls_trigger = Arc::clone(&c3);
            let trigger_task = tokio::spawn(async move {
                while calls_trigger.load(Ordering::SeqCst) < 1 {
                    tokio::task::yield_now().await;
                }
                gen_trigger.store(2, Ordering::Release);
                let _ = gw_trigger.send(2);
            });
            let res = wait_quote_with_reacquire(Duration::from_millis(10), move || {
                let g = Arc::clone(&g3);
                let gw = gw_rx3.clone();
                let rx = q_rx3.clone();
                let idx = c3.fetch_add(1, Ordering::SeqCst);
                async move {
                    if idx == 0 {
                        Ok((rx, 1, g, gw))
                    } else {
                        std::future::pending::<()>().await;
                        unreachable!()
                    }
                }
            })
            .await;
            let _ = trigger_task.await;
            res
        })
        .await
        .expect("stalled second acquire must be bounded by original 10 ms deadline")
        .expect("timeout returns Ok(None), not Err");
        assert!(stalled_res.is_none());

        // Part 4: if replacement publishes generation 2 in the gap AFTER the
        // state lock is released and BEFORE `wait_quote_with_reacquire` reads
        // `gen_watch`, comparing against the entry's locked `entry_gen` (1)
        // still detects `2 > 1` immediately and reacquires the gen-2 receiver
        // even when the gen-1 sender stays open.
        let s_gen4 = Arc::new(AtomicU64::new(1));
        let (gw_tx4, gw_rx4) = watch::channel(1u64);
        let (_old_tx4, old_rx4) = watch::channel::<TaggedQuote>(None);
        let (_new_tx4, new_rx4) = watch::channel::<TaggedQuote>(Some((
            2,
            StreamQuote {
                epic: epic.to_string(),
                bid: Some(300.0),
                offer: Some(301.0),
                dealing_flag: Some("DEAL".to_string()),
                timestamp: Some(4),
                received_at: Utc::now(),
            },
        )));
        let calls4 = Arc::new(AtomicU64::new(0));
        let g4 = Arc::clone(&s_gen4);
        let c4 = Arc::clone(&calls4);
        let gap_quote = tokio::time::timeout(
            Duration::from_secs(1),
            wait_quote_with_reacquire(Duration::from_secs(1), move || {
                let g = Arc::clone(&g4);
                let gw = gw_rx4.clone();
                let idx = c4.fetch_add(1, Ordering::SeqCst);
                let rx = if idx == 0 {
                    // Simulate replacement publishing gen 2 right after
                    // releasing `state.lock()` while returning the gen-1 rx.
                    g.store(2, Ordering::Release);
                    let _ = gw_tx4.send(2);
                    (old_rx4.clone(), 1)
                } else {
                    (new_rx4.clone(), 2)
                };
                async move { Ok((rx.0, rx.1, g, gw)) }
            }),
        )
        .await
        .expect("gap replacement must reacquire immediately without timing out")
        .expect("ok")
        .expect("fresh gen-2 snapshot received");
        assert_eq!(gap_quote.bid, Some(300.0));
        assert_eq!(calls4.load(Ordering::SeqCst), 2);

        // Part 5: when the transport is disconnected (`session_connected ==
        // false`) with an older gen-1 entry while `gen_watch` is already at
        // gen 2, returning `*gen_watch.borrow()` read under the state lock (2)
        // ensures the caller sleeps until `wait` expires with `acquire` called
        // only ONCE instead of spinning.
        let (shutdown_tx5, _) = watch::channel(false);
        let state5 = Arc::new(Mutex::new(new_test_state()));
        let base5 = Instant::now();
        {
            let mut guard = state5.lock().await;
            let _ = insert_mock_entry(&mut guard, epic, base5, 0, 1, shutdown_tx5.subscribe());
        }
        let s_gen5 = Arc::new(AtomicU64::new(2));
        let (_gw_tx5, gw_rx5) = watch::channel(2u64);
        let calls5 = Arc::new(AtomicU64::new(0));
        let st5 = Arc::clone(&state5);
        let g5 = Arc::clone(&s_gen5);
        let c5 = Arc::clone(&calls5);
        let disconnected_res = wait_quote_with_reacquire(Duration::from_millis(25), move || {
            let st = Arc::clone(&st5);
            let g = Arc::clone(&g5);
            let gw = gw_rx5.clone();
            let calls = Arc::clone(&c5);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let mut guard = st.lock().await;
                let watched_gen = *gw.borrow();
                let EntryAction::Reuse(rx) = guard
                    .plan_entry_action(
                        epic,
                        base5 + Duration::from_secs(1),
                        Duration::from_secs(5),
                        Duration::from_secs(30),
                        4,
                        2,
                        0,
                        false,
                    )
                    .expect("disconnected old entry reuses")
                else {
                    panic!("expected Reuse while disconnected");
                };
                Ok((rx, watched_gen, g, gw))
            }
        })
        .await
        .expect("disconnected timeout returns Ok(None)");
        assert!(disconnected_res.is_none());
        assert_eq!(
            calls5.load(Ordering::SeqCst),
            1,
            "disconnected lookup for an older-generation entry must sleep rather than spin"
        );
    }

    /// Regression for #157: after an outage longer than `activation_timeout`,
    /// a lookup queued on `state.lock()` ahead of `on_session_connected` sees
    /// `connected == false` until `on_session_connected` resets deadlines under
    /// the same lock, so it does not prematurely retire the entry.
    #[tokio::test]
    async fn test_reconnect_publishes_connected_only_after_resetting_deadlines_under_lock() {
        let epic = "IX.D.OUTAGE.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let state = Arc::new(Mutex::new(new_test_state()));
        let connected = Arc::new(AtomicBool::new(false));
        let base = Instant::now();

        let (_ev, _act, dropped) = {
            let mut guard = state.lock().await;
            insert_mock_entry(&mut guard, epic, base, 0, 1, shutdown_tx.subscribe())
        };

        // Simulate a lookup acquiring `state.lock()` ahead of the reconnect
        // handler after a long outage (`base + timeout * 5`). Because
        // `connected` is NOT flipped true before `on_session_connected` runs
        // under `state.lock()`, the lookup observes `connected == false` and
        // reuses the entry.
        let after_outage = base + timeout * 5;
        {
            let mut guard = state.lock().await;
            let action = guard
                .plan_entry_action(
                    epic,
                    after_outage,
                    timeout,
                    cooldown,
                    4,
                    1,
                    0,
                    connected.load(Ordering::Acquire),
                )
                .expect("queued lookup ahead of reconnect must reuse");
            assert!(matches!(action, EntryAction::Reuse(_)));
            assert!(!dropped.load(Ordering::SeqCst));
        }

        // Now the reconnect handler acquires `state.lock()`, resets deadlines,
        // and only then publishes `connected = true`.
        {
            let mut guard = state.lock().await;
            guard.on_session_connected(1, false, after_outage, 0);
            connected.store(true, Ordering::Release);
        }

        // Subsequent lookup immediately after reconnect sees `connected == true`
        // AND the refreshed `created_at`, so it still gets a full activation
        // window.
        {
            let mut guard = state.lock().await;
            let action = guard
                .plan_entry_action(
                    epic,
                    after_outage + Duration::from_secs(1),
                    timeout,
                    cooldown,
                    4,
                    1,
                    0,
                    connected.load(Ordering::Acquire),
                )
                .expect("post-reconnect lookup gets fresh grace window");
            assert!(matches!(action, EntryAction::Reuse(_)));
            assert!(!dropped.load(Ordering::SeqCst));
        }
    }

    /// Regression for #157: when the original `add` never reached IG, IG
    /// refuses the delete via `SessionEvent::RequestRejected` and never sends
    /// `SubscriptionEvent::Unsubscribed`. Because `unsubscribe_fn` already
    /// queued the delete ahead of any new `subscribe`, retirement aborts the
    /// old task after the remaining budget and reports `Completed` so recovery
    /// proceeds immediately instead of failing.
    #[tokio::test]
    async fn test_unsubscribe_queued_without_unsubscribed_event_completes_retirement() {
        let epic = "IX.D.NO_UNSUB.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = new_test_state();
        let base = Instant::now();

        let (_ev, _act, dropped) =
            insert_mock_entry(&mut state, epic, base, 0, 1, shutdown_tx.subscribe());

        let action = state
            .plan_entry_action(epic, base + timeout, timeout, cooldown, 4, 1, 1, true)
            .expect("plan retirement");
        let EntryAction::StartRetirement {
            old_entry,
            retire_tx,
            mut done_rx,
        } = action
        else {
            panic!("expected StartRetirement");
        };

        // `unsubscribe_fn` returns immediately (delete queued), but no
        // `SubscriptionEvent::Unsubscribed` is ever sent on `_ev`.
        let task = spawn_retirement_task(
            old_entry,
            |_sub_id| async {},
            Duration::from_millis(40),
            retire_tx,
            shutdown_tx.subscribe(),
        );
        state.retiring.insert(
            epic.to_string(),
            RetirementHandle {
                issued_gen: 1,
                done_rx: done_rx.clone(),
                task,
            },
        );

        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            done_rx.wait_for(|&s| s != RetirementOutcome::Pending),
        )
        .await
        .expect("retirement finishes within remaining grace budget")
        .expect("retire_tx open");
        assert_eq!(
            *outcome,
            RetirementOutcome::Completed,
            "queued unsubscribe without Unsubscribed event must complete retirement so recovery proceeds"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "old subscription stream must be dropped before replacement"
        );
    }

    /// Regression for #157: completed retirements (and any panicked/finished
    /// retirement tasks that never sent a terminal outcome) are reaped across
    /// ALL EPICs when rotating with capacity 1, so `retiring` never accumulates.
    #[tokio::test]
    async fn test_completed_and_panicked_retirements_reaped_across_epics() {
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = new_test_state();
        let base = Instant::now();

        // Simulate 4 cancelled callers across 4 distinct EPICs whose
        // retirements finish in the background.
        for i in 0..4usize {
            let epic = format!("IX.D.ROTATE.{i}.IP");
            let (ev, _act, _drp) =
                insert_mock_entry(&mut state, &epic, base, 0, 1, shutdown_tx.subscribe());
            let EntryAction::StartRetirement {
                old_entry,
                retire_tx,
                mut done_rx,
            } = state
                .plan_entry_action(&epic, base + timeout, timeout, cooldown, 1, 1, 1, true)
                .expect("plan retirement")
            else {
                panic!("expected StartRetirement");
            };
            let task = spawn_retirement_task(
                old_entry,
                move |_| async move {
                    let _ = ev.send(SubscriptionEvent::Unsubscribed);
                },
                Duration::from_secs(1),
                retire_tx,
                shutdown_tx.subscribe(),
            );
            state.retiring.insert(
                epic,
                RetirementHandle {
                    issued_gen: 1,
                    done_rx: done_rx.clone(),
                    task,
                },
            );
            let _ = done_rx.wait_for(|&s| s != RetirementOutcome::Pending).await;
        }

        // Also insert a retirement handle whose task exited without sending
        // Completed (e.g. panic/abort) — must be reaped so callers never spin.
        let (_pending_tx, pending_rx) = watch::channel(RetirementOutcome::Pending);
        let exited_task = tokio::spawn(async {});
        let _ = tokio::time::sleep(Duration::from_millis(10)).await;
        state.retiring.insert(
            "IX.D.PANICKED.IP".to_string(),
            RetirementHandle {
                issued_gen: 1,
                done_rx: pending_rx,
                task: exited_task,
            },
        );
        // Iterations 0..3 were already reaped by each subsequent
        // `plan_entry_action` call, leaving only iteration 3 + the panicked
        // handle (2 total, never accumulating across the 4 rotating EPICs).
        assert_eq!(state.retiring.len(), 2);

        // Requesting a brand-new EPIC reaps ALL 5 finished retirements across
        // EPICs!
        let next = state
            .plan_entry_action(
                "IX.D.FRESH.IP",
                base + timeout,
                timeout,
                cooldown,
                1,
                1,
                1,
                true,
            )
            .expect("fresh epic plans cleanly");
        assert!(matches!(next, EntryAction::Subscribe));
        assert!(
            state.retiring.is_empty(),
            "all completed and finished retirement handles must be reaped across EPICs"
        );
    }

    /// Regression for #157: with capacity 1, if A recovers on its 3rd attempt
    /// and activates, and B immediately evicts A, A's recovery counter must be
    /// cleared on eviction so re-subscribing to A does not fail on its first
    /// timeout. Also verifies retained recovery counters are bounded.
    #[tokio::test]
    async fn test_evicting_activated_entry_clears_recovery_attempts_and_bounds_retained_counters() {
        let epic_a = "IX.D.CAP1.A.IP";
        let epic_b = "IX.D.CAP1.B.IP";
        let timeout = Duration::from_secs(5);
        let cooldown = Duration::from_secs(30);
        let (shutdown_tx, _) = watch::channel(false);
        let mut state = new_test_state();
        let base = Instant::now();

        state.recovery_attempts.insert(
            epic_a.to_string(),
            RecoveryState {
                attempts: MAX_UNACTIVATED_RECOVERIES,
                cooldown_until: None,
                last_updated: base,
            },
        );
        let (_tx_a, act_a, _drop_a) =
            insert_mock_entry(&mut state, epic_a, base, 0, 1, shutdown_tx.subscribe());
        act_a.store(1, Ordering::Release);

        // Request B with capacity 1: evicting activated A clears A's counter.
        let evicted = state.evict_lru_to_make_room(1, base + Duration::from_secs(1), 1);
        assert_eq!(evicted.len(), 1);
        for e in evicted {
            e.task.abort();
        }
        assert!(
            !state.recovery_attempts.contains_key(epic_a),
            "evicting an activated entry must clear its prior recovery_attempts"
        );

        let (_tx_b, _act_b, _drop_b) = insert_mock_entry(
            &mut state,
            epic_b,
            base + Duration::from_secs(1),
            0,
            1,
            shutdown_tx.subscribe(),
        );
        for e in state.evict_lru_to_make_room(1, base + Duration::from_secs(2), 1) {
            e.task.abort();
        }
        let t_a2 = base + Duration::from_secs(2);
        let (_tx_a2, _act_a2, _drop_a2) =
            insert_mock_entry(&mut state, epic_a, t_a2, 0, 1, shutdown_tx.subscribe());
        let first_timeout = resolve_for_test(
            &mut state,
            epic_a,
            t_a2 + timeout,
            timeout,
            cooldown,
            1,
            1,
            1,
            true,
        )
        .await
        .expect("re-subscribed A must get a fresh budget after prior activation");
        assert!(first_timeout.is_none());
        assert_eq!(
            state.recovery_attempts.get(epic_a).map(|r| r.attempts),
            Some(1)
        );

        for i in 0..100usize {
            state.recovery_attempts.insert(
                format!("EVICTED.{i}"),
                RecoveryState {
                    attempts: 1,
                    cooldown_until: None,
                    last_updated: base + Duration::from_millis(i as u64),
                },
            );
        }
        state.prune_recovery_attempts(base + Duration::from_secs(10), 64);
        assert!(
            state.recovery_attempts.len() <= 64,
            "retained recovery counters must stay bounded"
        );
    }
}
