/******************************************************************************
   Author: Joaquín Béjar García
   Email: jb@taunais.com
   Date: 30/10/25
******************************************************************************/

//! Dynamic market streaming with thread-safe subscription management.
//!
//! This module provides a wrapper around `StreamerClient` that allows dynamic
//! addition and removal of market subscriptions from multiple threads.

use crate::application::client::{Client, StreamerClient};
use crate::error::AppError;
use crate::model::streaming::StreamingPriceField;
use crate::presentation::price::PriceData;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{Mutex, Notify, RwLock, mpsc, watch};
use tracing::{debug, info, warn};

/// How long [`DynamicMarketStreamer::reconnect`] waits for the previous
/// connection to confirm it has closed before starting the next one.
///
/// This is a safety bound on a handshake, not a guess at how long teardown
/// takes: the normal path completes as soon as the old connection task signals,
/// and exceeding this only produces a warning.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

type StartingCancelSlot = Arc<StdMutex<Option<(u64, Arc<Notify>)>>>;

/// Outcome reported by the background streaming task once it has finished
/// closing its Lightstreamer session.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ShutdownOutcome {
    /// Transport closed cleanly.
    Clean,
    /// Transport returned an error during `disconnect()`.
    Failed(String),
}

/// Drop guard that releases an in-flight startup reservation only if the slot
/// still holds the same generation.
struct StartingReservation {
    slot: StartingCancelSlot,
    generation: u64,
}

impl Drop for StartingReservation {
    fn drop(&mut self) {
        let mut guard = match self.slot.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.as_ref().is_some_and(|(g, _)| *g == self.generation) {
            *guard = None;
        }
    }
}

/// Dynamic market streamer with thread-safe subscription management.
///
/// This struct wraps a `StreamerClient` and provides methods to dynamically
/// add, remove, and clear market subscriptions. All operations are thread-safe
/// and can be called from multiple threads concurrently.
///
/// # Examples
///
/// ```ignore
/// use ig_client::application::dynamic_streamer::DynamicMarketStreamer;
/// use ig_client::model::streaming::StreamingPriceField;
/// use std::collections::HashSet;
///
/// #[tokio::main]
/// async fn main() -> Result<(), ig_client::error::AppError> {
///     // Create fields to subscribe to
///     let fields = HashSet::from([
///         StreamingPriceField::BidPrice1,
///         StreamingPriceField::AskPrice1,
///     ]);
///
///     // Create the dynamic streamer
///     let mut streamer = DynamicMarketStreamer::new(fields);
///
///     // Get the receiver for price updates
///     let mut receiver = streamer.get_receiver().await?;
///
///     // Add markets from different threads
///     let streamer_clone = streamer.clone();
///     tokio::spawn(async move {
///         if let Err(e) = streamer_clone.add("IX.D.DAX.DAILY.IP".to_string()).await {
///             tracing::error!("Failed to add market: {}", e);
///         }
///     });
///
///     // Start receiving updates
///     tokio::spawn(async move {
///         while let Some(price_data) = receiver.recv().await {
///             println!("Price update: {}", price_data);
///         }
///     });
///
///     // Connect and run
///     streamer.connect(None).await?;
///     Ok(())
/// }
/// ```
pub struct DynamicMarketStreamer {
    /// Optional caller-supplied REST `Client` (controls the account used for
    /// `PRICE:{accountId}:{epic}` subscriptions instead of reading from env).
    client: Option<Client>,
    /// Set of EPICs currently subscribed
    epics: Arc<RwLock<HashSet<String>>>,
    /// Price fields to subscribe to (`PRICE:{accountId}:{epic}`)
    fields: HashSet<StreamingPriceField>,
    /// Channel sender for price updates
    price_tx: Arc<RwLock<Option<mpsc::UnboundedSender<PriceData>>>>,
    /// Channel receiver for price updates (taken on first get_receiver call)
    price_rx: Arc<RwLock<Option<mpsc::UnboundedReceiver<PriceData>>>>,
    /// Observable connection-status channel (`true` while connected, `false`
    /// when disconnected or when an upstream subscription closes/is refused).
    /// Serves as the single source of truth for [`Self::is_connected`] and
    /// [`Self::subscribe_status`].
    status_tx: Arc<watch::Sender<bool>>,
    /// Shutdown signal for current connection
    shutdown_signal: Arc<RwLock<Option<Arc<Notify>>>>,
    /// Completion handshake for the current connection task: flips to `Some`
    /// once the task has closed its Lightstreamer session and is about to exit,
    /// carrying whether the transport close succeeded. Using a `watch` channel
    /// allows waiting on a clone so cancelling a `disconnect()` future never
    /// loses the ability to confirm teardown.
    stopped_signal: Arc<RwLock<Option<watch::Receiver<Option<ShutdownOutcome>>>>>,
    /// Serializes state transitions (`start`, `reconnect`, `disconnect`) across
    /// all clones without being held across network login/subscription I/O.
    lifecycle_lock: Arc<Mutex<()>>,
    /// Cancellation notifier for an in-flight startup sequence, tagged with its
    /// owning generation. Stored in a synchronous `std::sync::Mutex` so a
    /// `Drop` guard can always release the reservation when a startup future is
    /// cancelled/dropped mid-await.
    starting_cancel: StartingCancelSlot,
    /// Monotonic connection generation. Bumped on every startup and shutdown;
    /// a connection task or forwarder only updates state / emits ticks while
    /// its captured generation is still current.
    generation: Arc<AtomicU64>,
}

impl DynamicMarketStreamer {
    /// Creates a new dynamic market streamer.
    ///
    /// Construction only wires up in-memory channels and state, so it neither
    /// awaits nor fails; establishing the network connection happens later in
    /// [`start`](Self::start).
    ///
    /// # Arguments
    ///
    /// * `fields` - Set of market data fields to receive (e.g., BID, OFFER, etc.)
    ///
    /// # Returns
    ///
    /// A new `DynamicMarketStreamer` instance.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let fields = HashSet::from([
    ///     StreamingPriceField::BidPrice1,
    ///     StreamingPriceField::AskPrice1,
    /// ]);
    /// let streamer = DynamicMarketStreamer::new(fields);
    /// ```
    #[must_use]
    pub fn new(fields: HashSet<StreamingPriceField>) -> Self {
        Self::build(None, fields)
    }

    /// Creates a new dynamic market streamer bound to an existing [`Client`].
    ///
    /// Prefer this constructor when the caller already manages a [`Client`]
    /// (for example after `switch_account` or in a multi-account service), so
    /// `PRICE:{accountId}:{epic}` subscriptions use that client's account and
    /// session rather than reading credentials from the process environment.
    #[must_use]
    pub fn with_client(client: Client, fields: HashSet<StreamingPriceField>) -> Self {
        Self::build(Some(client), fields)
    }

    fn build(client: Option<Client>, fields: HashSet<StreamingPriceField>) -> Self {
        let (price_tx, price_rx) = mpsc::unbounded_channel();
        let (status_tx, _) = watch::channel(false);

        Self {
            client,
            epics: Arc::new(RwLock::new(HashSet::new())),
            fields,
            price_tx: Arc::new(RwLock::new(Some(price_tx))),
            price_rx: Arc::new(RwLock::new(Some(price_rx))),
            status_tx: Arc::new(status_tx),
            shutdown_signal: Arc::new(RwLock::new(None)),
            stopped_signal: Arc::new(RwLock::new(None)),
            lifecycle_lock: Arc::new(Mutex::new(())),
            starting_cancel: Arc::new(StdMutex::new(None)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Returns whether the streamer currently holds an active connection.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        *self.status_tx.borrow()
    }

    /// Subscribes to observable connection-status transitions (`true` when
    /// connected, `false` when disconnected or when an upstream `PRICE:`
    /// subscription closes/is refused).
    ///
    /// After a refusal the streamer is stopped, so calling [`remove`](Self::remove)
    /// only takes the refused EPIC out of the list; call [`start`](Self::start)
    /// again to resume streaming the remaining EPICs.
    #[must_use]
    pub fn subscribe_status(&self) -> watch::Receiver<bool> {
        self.status_tx.subscribe()
    }

    /// Adds a market EPIC to the subscription list.
    ///
    /// If the streamer is already connected, this will reconnect with the updated list.
    ///
    /// # Arguments
    ///
    /// * `epic` - The market EPIC to subscribe to
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the EPIC was added successfully.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// streamer.add("IX.D.DAX.DAILY.IP".to_string()).await?;
    /// ```
    pub async fn add(&self, epic: String) -> Result<(), AppError> {
        let mut epics = self.epics.write().await;

        if epics.contains(&epic) {
            debug!("EPIC {} already subscribed", epic);
            return Ok(());
        }

        epics.insert(epic.clone());
        info!("Added EPIC {} to subscription list", epic);
        drop(epics); // Release lock

        // If already connected, reconnect with new list
        if self.is_connected() {
            self.reconnect().await?;
        }

        Ok(())
    }

    /// Removes a market EPIC from the subscription list.
    ///
    /// If the streamer is already connected, this will reconnect with the updated list.
    ///
    /// # Arguments
    ///
    /// * `epic` - The market EPIC to remove
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the EPIC was removed successfully.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// streamer.remove("IX.D.DAX.DAILY.IP".to_string()).await?;
    /// ```
    pub async fn remove(&self, epic: String) -> Result<(), AppError> {
        let mut epics = self.epics.write().await;

        let was_removed = epics.remove(&epic);
        if was_removed {
            info!("Removed EPIC {} from subscription list", epic);
        } else {
            debug!("EPIC {} was not in subscription list", epic);
        }
        drop(epics); // Release lock

        // If already connected and something was removed, reconnect
        if was_removed && self.is_connected() {
            self.reconnect().await?;
        }

        Ok(())
    }

    /// Clears all market EPICs from the subscription list.
    ///
    /// If the streamer is connected, the live connection is shut down so it
    /// stops forwarding updates for the cleared EPICs, mirroring [`remove`]:
    /// the current connection is signalled and, because reconnection no-ops on
    /// an empty EPIC set, no new connection is started. After this call the
    /// streamer reports as disconnected.
    ///
    /// [`remove`]: DynamicMarketStreamer::remove
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` when all EPICs have been cleared and, if it was
    /// connected, the connection has been signalled to stop.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// streamer.clear().await?;
    /// ```
    pub async fn clear(&self) -> Result<(), AppError> {
        let mut epics = self.epics.write().await;
        let count = epics.len();
        epics.clear();
        info!("Cleared {} EPICs from subscription list", count);
        drop(epics); // Release lock before touching connection state

        // If connected or starting, shut the live connection (or in-flight
        // startup) down so data flow actually stops. `reconnect` handles
        // `is_connected` under `lifecycle_lock` so it cannot race with a newer
        // `start()` from another clone.
        let is_starting = match self.starting_cancel.lock() {
            Ok(g) => g.is_some(),
            Err(p) => p.into_inner().is_some(),
        };
        let active = self.is_connected() || is_starting;
        if active {
            self.reconnect().await?;
        }

        Ok(())
    }

    /// Gets the current list of subscribed EPICs.
    ///
    /// # Returns
    ///
    /// Returns a vector containing all currently subscribed EPICs.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let epics = streamer.get_epics().await;
    /// println!("Subscribed to {} markets", epics.len());
    /// ```
    pub async fn get_epics(&self) -> Vec<String> {
        let epics = self.epics.read().await;
        epics.iter().cloned().collect()
    }

    /// Gets the receiver for price updates.
    ///
    /// This method can only be called once. Subsequent calls will return an error.
    ///
    /// # Returns
    ///
    /// Returns a receiver channel for `PriceData` updates, or an error if the
    /// receiver has already been taken.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let mut receiver = streamer.get_receiver().await?;
    /// tokio::spawn(async move {
    ///     while let Some(price_data) = receiver.recv().await {
    ///         println!("Price update: {}", price_data);
    ///     }
    /// });
    /// ```
    pub async fn get_receiver(&self) -> Result<mpsc::UnboundedReceiver<PriceData>, AppError> {
        let mut rx_lock = self.price_rx.write().await;
        rx_lock
            .take()
            .ok_or_else(|| AppError::InvalidInput("Receiver already taken".to_string()))
    }

    /// Signals the active connection (or in-flight startup) to shut down and
    /// waits up to [`SHUTDOWN_GRACE`] for its teardown handshake.
    ///
    /// Invalidates `generation` before signalling so any surviving forwarder
    /// or superseded startup cannot publish ticks or clobber state. Caller
    /// MUST hold `self.lifecycle_lock`.
    ///
    /// Returns `(stopped_generation, close_error)` where `close_error` is
    /// `Some(msg)` if the previous task finished but reported a transport close
    /// error. Callers that are tearing down for a reconnect can log and
    /// continue, while public `disconnect()` surfaces it as an error.
    ///
    /// # Errors
    /// Returns [`AppError::WebSocketError`] if the active connection task drops
    /// its completion sender without confirming teardown or fails to confirm
    /// shutdown within [`SHUTDOWN_GRACE`].
    async fn stop_active_locked(&self) -> Result<(u64, Option<String>), AppError> {
        // Invalidate the current generation first so any surviving forwarder
        // stops emitting ticks and any in-flight startup discards its session.
        let stopped_generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let cancel = {
            let mut guard = match self.starting_cancel.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.take().map(|(_, notify)| notify)
        };
        if let Some(cancel) = cancel {
            cancel.notify_one();
        }

        let stopped = {
            let mut shutdown_lock = self.shutdown_signal.write().await;
            if let Some(signal) = shutdown_lock.take() {
                signal.notify_one();
            }
            self.stopped_signal.read().await.clone()
        };

        let _ = self.status_tx.send_replace(false);

        let mut close_error = None;
        if let Some(mut stopped) = stopped {
            let wait_result =
                tokio::time::timeout(SHUTDOWN_GRACE, stopped.wait_for(|done| done.is_some()))
                    .await
                    .map(|inner| inner.map(|outcome_ref| outcome_ref.clone()));
            match wait_result {
                Ok(Ok(outcome)) => {
                    *self.stopped_signal.write().await = None;
                    if let Some(ShutdownOutcome::Failed(msg)) = outcome {
                        close_error = Some(msg);
                    }
                }
                Ok(Err(_)) => {
                    *self.stopped_signal.write().await = None;
                    warn!("previous streaming connection task exited without confirming shutdown");
                    return Err(AppError::WebSocketError(
                        "previous streaming connection exited without confirming shutdown"
                            .to_string(),
                    ));
                }
                Err(_) => {
                    warn!(
                        grace_ms = SHUTDOWN_GRACE.as_millis(),
                        "previous streaming connection did not confirm shutdown in time"
                    );
                    return Err(AppError::WebSocketError(format!(
                        "previous streaming connection did not confirm shutdown within {}ms",
                        SHUTDOWN_GRACE.as_millis()
                    )));
                }
            }
        }
        Ok((stopped_generation, close_error))
    }

    /// Reconnects the streamer with the current list of EPICs.
    ///
    /// This method disconnects the current client and creates a new one with
    /// the updated EPIC list.
    ///
    /// The old connection is signalled and then *waited for*: its task reports
    /// completion through the `stopped` handshake, so the new session is only
    /// opened once the old one has closed. There is no timed sleep here — the
    /// wait is bounded by [`SHUTDOWN_GRACE`] purely so a wedged teardown cannot
    /// stall the caller forever.
    async fn reconnect(&self) -> Result<(), AppError> {
        info!("Reconnecting with updated EPIC list...");

        let (stopped_generation, close_error) = {
            let _lifecycle = self.lifecycle_lock.lock().await;
            self.stop_active_locked().await?
        };
        if let Some(msg) = close_error {
            warn!(
                error = %msg,
                "previous streaming connection reported close error; continuing reconnect"
            );
        }

        // Start new connection if EPICs remain, passing `stopped_generation` so
        // if another clone calls `disconnect()` in the gap after releasing
        // `lifecycle_lock`, `start_internal` sees the generation mismatch and
        // gives up instead of reopening the stream.
        self.start_internal(Some(stopped_generation)).await
    }

    /// Spawns the forwarding task from an upstream `PRICE:` receiver into the
    /// shared consumer channel. If the upstream stream closes while
    /// `my_generation` is still current (for example, IG refused an item), it
    /// updates the observable status to `false` and signals `shutdown` so the
    /// connection task tears down instead of leaving callers waiting forever.
    fn spawn_forwarder_with_tx(
        &self,
        price_tx: &Option<mpsc::UnboundedSender<PriceData>>,
        mut receiver: mpsc::UnboundedReceiver<PriceData>,
        signal: Arc<Notify>,
        my_generation: u64,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let fwd_generation = Arc::clone(&self.generation);
        let fwd_status = Arc::clone(&self.status_tx);
        price_tx.as_ref().map(|tx| {
            let tx = tx.clone();
            tokio::spawn(async move {
                while let Some(price_data) = receiver.recv().await {
                    if fwd_generation.load(Ordering::SeqCst) != my_generation {
                        break;
                    }
                    if tx.send(price_data).is_err() {
                        warn!("Failed to send price update: receiver dropped");
                        break;
                    }
                }
                if fwd_generation.load(Ordering::SeqCst) == my_generation {
                    warn!(
                        "PRICE subscription stream closed unexpectedly; signalling streamer shutdown"
                    );
                    let _ = fwd_status.send_replace(false);
                    signal.notify_one();
                }
                debug!("Subscription forwarding task ended");
            })
        })
    }

    /// Publishes the connected status and spawns the forwarding task for a
    /// live upstream `PRICE:` receiver without any `.await` points. Publishing
    /// `true` *before* spawning the forwarder guarantees that an
    /// immediately-closed upstream receiver transitions `status_tx` from
    /// `true` → `false` and cannot have its disconnect overwritten back to
    /// `true`.
    fn activate_forwarder_with_tx(
        &self,
        price_tx: &Option<mpsc::UnboundedSender<PriceData>>,
        receiver: mpsc::UnboundedReceiver<PriceData>,
        signal: Arc<Notify>,
        my_generation: u64,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let _ = self.status_tx.send_replace(true);
        self.spawn_forwarder_with_tx(price_tx, receiver, signal, my_generation)
    }

    /// Internal method to start a connection without holding `lifecycle_lock`
    /// across network I/O.
    ///
    /// Reserves a cancellable starting state under `lifecycle_lock`, performs
    /// login and subscription outside the lock while observing cancellation,
    /// and reconciles any EPIC mutations that arrived during setup before
    /// publishing the live session.
    async fn start_internal(&self, mut expected_generation: Option<u64>) -> Result<(), AppError> {
        loop {
            let (epics, my_generation, cancel, _reservation) = {
                let _lifecycle = self.lifecycle_lock.lock().await;
                if let Some(expected) = expected_generation
                    && self.generation.load(Ordering::SeqCst) != expected
                {
                    debug!("startup superseded before starting; aborting reconnect");
                    return Ok(());
                }
                let already_starting = match self.starting_cancel.lock() {
                    Ok(g) => g.is_some(),
                    Err(p) => p.into_inner().is_some(),
                };
                if self.is_connected() || already_starting {
                    debug!(
                        "DynamicMarketStreamer is already connected or starting; ignoring duplicate start"
                    );
                    return Ok(());
                }

                // If a previous disconnect was cancelled or timed out while
                // teardown was still running, wait for the old session to
                // finish before starting a new one so `stopped_signal` cannot
                // be overwritten while the old task is still closing. When a
                // prior session already ended on its own, its outcome is
                // already `Some(_)` and we simply clear the stale receiver.
                let pending_stopped = self.stopped_signal.read().await.clone();
                if let Some(mut stopped) = pending_stopped {
                    let still_pending = stopped.borrow().is_none();
                    if still_pending {
                        let wait_result = tokio::time::timeout(
                            SHUTDOWN_GRACE,
                            stopped.wait_for(|done| done.is_some()),
                        )
                        .await
                        .map(|inner| inner.map(|_| ()));
                        match wait_result {
                            Ok(Ok(())) | Ok(Err(_)) => {
                                *self.stopped_signal.write().await = None;
                            }
                            Err(_) => {
                                warn!(
                                    grace_ms = SHUTDOWN_GRACE.as_millis(),
                                    "previous streaming connection still shutting down; refusing start"
                                );
                                return Err(AppError::WebSocketError(format!(
                                    "previous streaming connection did not confirm shutdown within {}ms",
                                    SHUTDOWN_GRACE.as_millis()
                                )));
                            }
                        }
                    } else {
                        *self.stopped_signal.write().await = None;
                    }
                }

                let epics = self.get_epics().await;
                if epics.is_empty() {
                    warn!("No EPICs to subscribe to");
                    return Ok(());
                }

                let my_generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                expected_generation = Some(my_generation);
                let cancel = Arc::new(Notify::new());
                {
                    let mut guard = match self.starting_cancel.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    *guard = Some((my_generation, Arc::clone(&cancel)));
                }
                let reservation = StartingReservation {
                    slot: Arc::clone(&self.starting_cancel),
                    generation: my_generation,
                };
                (epics, my_generation, cancel, reservation)
            };

            info!("Starting connection with {} EPICs", epics.len());
            let subscribed_set: HashSet<String> = epics.iter().cloned().collect();
            let fields = self.fields.clone();

            let setup_result: Result<
                Option<(StreamerClient, mpsc::UnboundedReceiver<PriceData>)>,
                AppError,
            > = tokio::select! {
                () = cancel.notified() => {
                    debug!("in-flight startup cancelled by disconnect/reconnect");
                    Ok(None)
                }
                res = async {
                    let mut new_client = match &self.client {
                        Some(client) => StreamerClient::with_client(client).await?,
                        None => StreamerClient::new().await?,
                    };
                    let receiver = new_client.price_subscribe(epics, fields).await?;
                    Ok::<_, AppError>((new_client, receiver))
                } => res.map(Some),
            };

            let (new_client, receiver) = match setup_result {
                Ok(Some(pair)) => pair,
                Ok(None) => return Ok(()),
                Err(e) => return Err(e),
            };

            // Re-acquire lifecycle_lock ONLY to decide publish vs discard vs
            // retry. Never await `new_client.disconnect()` while holding
            // `lifecycle_lock` so a stalled teardown cannot block other calls.
            enum PublishDecision {
                Published,
                Discard(StreamerClient, mpsc::UnboundedReceiver<PriceData>),
                Retry(StreamerClient, mpsc::UnboundedReceiver<PriceData>),
            }

            let decision = {
                let _lifecycle = self.lifecycle_lock.lock().await;
                drop(_reservation);

                if self.generation.load(Ordering::SeqCst) != my_generation {
                    debug!("startup superseded before publish; discarding session");
                    PublishDecision::Discard(new_client, receiver)
                } else {
                    // Hold `epics` read guard while acquiring the remaining
                    // state guards so no concurrent `add`/`remove`/`clear` can
                    // slip in and no `.await` occurs after setting
                    // `is_connected = true`.
                    let current_epics = self.epics.read().await;
                    if current_epics.is_empty() {
                        debug!("EPIC set emptied during startup; discarding session");
                        PublishDecision::Discard(new_client, receiver)
                    } else if *current_epics != subscribed_set {
                        debug!("EPIC set changed during startup; reconciling with updated list");
                        PublishDecision::Retry(new_client, receiver)
                    } else {
                        let price_tx_guard = self.price_tx.read().await;
                        let mut shutdown_guard = self.shutdown_signal.write().await;
                        let mut stopped_guard = self.stopped_signal.write().await;

                        // No `.await` points remain before publication finishes.
                        // Create new shutdown signal and its completion handshake
                        // before spawning the forwarder so an upstream subscription
                        // refusal/closure signals shutdown.
                        let signal = Arc::new(Notify::new());
                        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(None);
                        *shutdown_guard = Some(Arc::clone(&signal));
                        *stopped_guard = Some(stopped_rx);

                        // Publish `true` BEFORE spawning the forwarder so an
                        // immediately-closed upstream receiver transitions
                        // `true` → `false` and cannot be overwritten back to `true`.
                        let forwarder = self.activate_forwarder_with_tx(
                            &price_tx_guard,
                            receiver,
                            Arc::clone(&signal),
                            my_generation,
                        );

                        // Spawn connection task in background
                        let status_tx = Arc::clone(&self.status_tx);
                        let generation = Arc::clone(&self.generation);

                        tokio::spawn(async move {
                            let mut c = new_client;
                            let (result, close_outcome) = {
                                let r = c.connect(Some(signal)).await;
                                let close_outcome = match c.disconnect().await {
                                    Ok(()) => ShutdownOutcome::Clean,
                                    Err(e) => {
                                        tracing::error!("Error closing streamer session: {}", e);
                                        ShutdownOutcome::Failed(e.to_string())
                                    }
                                };
                                (r, close_outcome)
                            };

                            if generation.load(Ordering::SeqCst) == my_generation {
                                let _ = status_tx.send_replace(false);
                            }

                            match result {
                                Ok(()) => info!("Connection task completed successfully"),
                                Err(e) => tracing::error!("Connection task failed: {:?}", e),
                            }

                            if let Some(forwarder) = forwarder
                                && let Err(e) = forwarder.await
                            {
                                warn!(error = %e, "price forwarding task did not exit cleanly");
                            }

                            let _ = stopped_tx.send(Some(close_outcome));
                        });

                        info!("Connection task started in background");
                        PublishDecision::Published
                    }
                }
            };

            // Disconnect discarded/retried clients *outside* `lifecycle_lock`.
            match decision {
                PublishDecision::Published => return Ok(()),
                PublishDecision::Discard(mut client, rx) => {
                    drop(rx);
                    let _ = client.disconnect().await;
                    return Ok(());
                }
                PublishDecision::Retry(mut client, rx) => {
                    drop(rx);
                    let _ = client.disconnect().await;
                }
            }
        }
    }

    /// Starts the connection to the Lightstreamer server and subscribes to all initial EPICs.
    ///
    /// This method is idempotent when a connection is already active or
    /// starting: repeated or concurrent calls across clones return `Ok(())`
    /// without spawning a duplicate session. Call [`disconnect`](Self::disconnect)
    /// first to force a fresh session.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` immediately after starting the connection task.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Start connection
    /// streamer.start().await?;
    ///
    /// // Keep main thread alive
    /// tokio::signal::ctrl_c().await?;
    /// ```
    pub async fn start(&mut self) -> Result<(), AppError> {
        self.start_internal(None).await
    }

    /// Connects to the Lightstreamer server and blocks until shutdown.
    ///
    /// This is a convenience method that calls `start()` and then waits for a
    /// shutdown signal. Use `start()` if you need non-blocking behavior.
    ///
    /// Signal handling lives here rather than in `lightstreamer-rs`, which
    /// deliberately installs none: interpreting `SIGINT` is an application's
    /// decision, not a protocol client's.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` when the connection is closed gracefully.
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] if the connection could not be started, or if the
    /// Ctrl-C handler could not be installed — a streamer that cannot be
    /// stopped must not be reported as running.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Connect and block until shutdown
    /// streamer.connect().await?;
    /// ```
    pub async fn connect(&mut self) -> Result<(), AppError> {
        self.start().await?;

        let interrupted = tokio::signal::ctrl_c().await;

        // Disconnect either way: the streamer must not be left running because
        // the signal machinery failed.
        self.disconnect().await?;

        interrupted
            .map_err(|e| AppError::Generic(format!("could not wait for the interrupt signal: {e}")))
    }

    /// Disconnects from the Lightstreamer server.
    ///
    /// This method gracefully closes the connection to the server.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the disconnection was successful.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// streamer.disconnect().await?;
    /// ```
    pub async fn disconnect(&mut self) -> Result<(), AppError> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        let (_, close_error) = self.stop_active_locked().await?;
        if let Some(msg) = close_error {
            return Err(AppError::WebSocketError(format!(
                "previous streaming connection failed to close cleanly: {msg}"
            )));
        }
        info!("Disconnected from Lightstreamer server");
        Ok(())
    }
}

impl Clone for DynamicMarketStreamer {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            epics: Arc::clone(&self.epics),
            fields: self.fields.clone(),
            price_tx: Arc::clone(&self.price_tx),
            price_rx: Arc::clone(&self.price_rx),
            status_tx: Arc::clone(&self.status_tx),
            shutdown_signal: Arc::clone(&self.shutdown_signal),
            stopped_signal: Arc::clone(&self.stopped_signal),
            lifecycle_lock: Arc::clone(&self.lifecycle_lock),
            starting_cancel: Arc::clone(&self.starting_cancel),
            generation: Arc::clone(&self.generation),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DynamicMarketStreamer, ShutdownOutcome, StartingCancelSlot, StartingReservation, StdMutex,
    };
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::sync::Notify;

    const TEST_EPIC: &str = "IX.D.DAX.DAILY.IP";
    const OTHER_EPIC: &str = "IX.D.FTSE.DAILY.IP";

    // --- EPIC-set mutation while disconnected (no network required) --------

    #[tokio::test]
    async fn test_add_inserts_epic_when_not_connected() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());

        let result = streamer.add(TEST_EPIC.to_string()).await;

        assert!(result.is_ok(), "add should succeed: {result:?}");
        assert_eq!(
            streamer.get_epics().await,
            vec![TEST_EPIC.to_string()],
            "add must insert the EPIC into the subscription set"
        );
    }

    #[tokio::test]
    async fn test_add_is_idempotent_for_duplicate_epic() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());

        for _ in 0..3 {
            let result = streamer.add(TEST_EPIC.to_string()).await;
            assert!(result.is_ok(), "repeated add should succeed: {result:?}");
        }

        assert_eq!(
            streamer.get_epics().await.len(),
            1,
            "adding the same EPIC repeatedly must not create duplicates"
        );
    }

    #[tokio::test]
    async fn test_remove_absent_epic_is_noop() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        streamer.epics.write().await.insert(TEST_EPIC.to_string());

        let result = streamer.remove(OTHER_EPIC.to_string()).await;

        assert!(
            result.is_ok(),
            "removing an absent EPIC should succeed: {result:?}"
        );
        assert_eq!(
            streamer.get_epics().await,
            vec![TEST_EPIC.to_string()],
            "removing an absent EPIC must leave the set unchanged"
        );
    }

    #[tokio::test]
    async fn test_remove_existing_epic_when_not_connected_empties_set() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        streamer.epics.write().await.insert(TEST_EPIC.to_string());

        let result = streamer.remove(TEST_EPIC.to_string()).await;

        assert!(result.is_ok(), "remove should succeed: {result:?}");
        assert!(
            streamer.get_epics().await.is_empty(),
            "removing the only EPIC must empty the set"
        );
    }

    // --- get_receiver() is single-take -------------------------------------

    #[tokio::test]
    async fn test_get_receiver_can_only_be_taken_once() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());

        let first = streamer.get_receiver().await;
        assert!(
            first.is_ok(),
            "first get_receiver should hand out the receiver: {first:?}"
        );

        let second = streamer.get_receiver().await;
        assert!(
            second.is_err(),
            "second get_receiver must fail once the receiver has been taken"
        );
    }

    // --- is_connected transitions & disconnect shutdown handshake ----------

    #[tokio::test]
    async fn test_is_connected_transitions_on_disconnect() {
        let mut streamer = DynamicMarketStreamer::new(HashSet::new());

        // A freshly constructed streamer starts disconnected.
        assert!(
            !streamer.is_connected(),
            "a new streamer must start disconnected"
        );

        // Simulate the connected state that `start_internal` establishes on a
        // successful connection (offline: we set the same internal fields a live
        // connection would).
        let _ = streamer.status_tx.send_replace(true);
        let signal = Arc::new(Notify::new());
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        assert!(
            streamer.is_connected(),
            "streamer should report connected once a connection is live"
        );

        // Disconnecting transitions it back.
        let result = streamer.disconnect().await;
        assert!(result.is_ok(), "disconnect should succeed: {result:?}");
        assert!(
            !streamer.is_connected(),
            "disconnect must transition the streamer back to disconnected"
        );
    }

    #[tokio::test]
    async fn test_disconnect_signals_shutdown_and_marks_disconnected() {
        let mut streamer = DynamicMarketStreamer::new(HashSet::new());

        // Simulate a live connection with a parked shutdown waiter.
        let _ = streamer.status_tx.send_replace(true);
        let signal = Arc::new(Notify::new());
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        let waiter = tokio::spawn(async move { signal.notified().await });

        let result = streamer.disconnect().await;

        assert!(result.is_ok(), "disconnect should succeed: {result:?}");
        assert!(
            !streamer.is_connected(),
            "disconnect must mark the streamer disconnected"
        );
        // With a stored permit the waiter wakes deterministically.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .is_ok(),
            "the parked connection did not observe the shutdown signal from disconnect()"
        );
    }

    #[tokio::test]
    async fn test_remove_last_epic_while_connected_signals_reconnect() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());

        // Simulate a live connection subscribed to a single EPIC, with a
        // shutdown signal a connection task would be parked on.
        streamer.epics.write().await.insert(TEST_EPIC.to_string());
        let _ = streamer.status_tx.send_replace(true);
        let signal = Arc::new(Notify::new());
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));

        // Stand-in for the live connection waiting to be told to reconnect.
        let waiter = tokio::spawn(async move { signal.notified().await });

        // Removing the last EPIC while connected is an EPIC change: it must
        // signal the current connection. Because the resulting EPIC set is
        // empty, `reconnect` no-ops on the restart and never touches the
        // network, keeping this test fully offline.
        let result = streamer.remove(TEST_EPIC.to_string()).await;

        assert!(result.is_ok(), "remove should succeed: {result:?}");
        assert!(
            streamer.get_epics().await.is_empty(),
            "removing the last EPIC must empty the subscription set"
        );
        // The old connection's signal must have fired. With a stored permit the
        // waiter wakes deterministically.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .is_ok(),
            "the live connection did not observe the reconnect signal from remove()"
        );
    }

    // --- Task 4: clear() must stop data flow when connected ----------------

    #[tokio::test]
    async fn test_clear_when_not_connected_empties_epics() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        streamer.epics.write().await.insert(TEST_EPIC.to_string());

        let result = streamer.clear().await;

        assert!(result.is_ok(), "clear should succeed: {result:?}");
        assert!(
            streamer.get_epics().await.is_empty(),
            "EPIC set should be empty after clear"
        );
        assert!(
            !streamer.is_connected(),
            "should not report connected when it never was"
        );
    }

    #[tokio::test]
    async fn test_clear_when_connected_signals_shutdown_and_reports_stopped() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());

        // Simulate a live connection: one EPIC, connected, and a shutdown
        // signal that a connection task would be parked on.
        streamer.epics.write().await.insert(TEST_EPIC.to_string());
        let _ = streamer.status_tx.send_replace(true);
        let signal = Arc::new(Notify::new());
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));

        // Stand-in for the live connection waiting to be shut down.
        let waiter = tokio::spawn(async move { signal.notified().await });

        let result = streamer.clear().await;

        assert!(result.is_ok(), "clear should succeed: {result:?}");
        assert!(
            streamer.get_epics().await.is_empty(),
            "EPIC set should be empty after clear"
        );
        assert!(
            !streamer.is_connected(),
            "clear must mark the streamer disconnected so data flow stops"
        );
        // clear() must have signalled the live connection to shut down. With a
        // stored permit the waiter wakes deterministically.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .is_ok(),
            "live connection did not observe the shutdown signal from clear()"
        );
    }

    #[tokio::test]
    async fn test_superseded_generation_does_not_clear_is_connected() {
        // Models the connection-task teardown race: a newer generation is live
        // (is_connected == true) while an older, superseded task finishes tearing
        // its connection down. The superseded task must NOT clear the flag.
        let streamer = DynamicMarketStreamer::new(HashSet::new());

        // A newer connection has come up: bump the generation and mark connected.
        let newer = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = streamer.status_tx.send_replace(true);

        // An older task captured an earlier generation.
        let older = newer - 1;

        // Replicate the task's exit guard for the superseded (older) generation.
        if streamer.generation.load(Ordering::SeqCst) == older {
            let _ = streamer.status_tx.send_replace(false);
        }
        assert!(
            streamer.is_connected(),
            "a superseded generation must not clear is_connected on the newer one"
        );

        // The current generation's own teardown still clears it.
        if streamer.generation.load(Ordering::SeqCst) == newer {
            let _ = streamer.status_tx.send_replace(false);
        }
        assert!(
            !streamer.is_connected(),
            "the current generation's teardown must clear is_connected"
        );
    }

    /// Regression for #135: calling `start()` when already connected is a
    /// no-op (idempotent) across clones, and `disconnect()` waits for the
    /// `watch`-based teardown handshake cleanly.
    #[tokio::test]
    async fn test_start_is_idempotent_when_connected_and_disconnect_awaits_handshake() {
        let mut streamer = DynamicMarketStreamer::new(HashSet::new());
        streamer.epics.write().await.insert(TEST_EPIC.to_string());
        let _ = streamer.status_tx.send_replace(true);
        let gen_before = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let signal = Arc::new(Notify::new());
        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(None);
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        *streamer.stopped_signal.write().await = Some(stopped_rx);

        // Calling start() again while connected must be a no-op without bumping
        // generation or overwriting shutdown handles.
        let mut clone = streamer.clone();
        streamer.start().await.expect("duplicate start is ok");
        clone.start().await.expect("clone duplicate start is ok");
        assert_eq!(streamer.generation.load(Ordering::SeqCst), gen_before);

        // Spawn a mock connection task that completes its watch handshake when
        // signalled.
        let conn_task = tokio::spawn(async move {
            signal.notified().await;
            let _ = stopped_tx.send(Some(ShutdownOutcome::Clean));
        });

        tokio::time::timeout(Duration::from_secs(2), streamer.disconnect())
            .await
            .expect("disconnect completes within timeout")
            .expect("disconnect succeeds");
        assert!(!streamer.is_connected());
        conn_task.await.expect("mock connection task exited");
    }

    /// Regression for #135: a dropped completion sender returns a typed
    /// shutdown error and invalidates `generation` so a surviving forwarder
    /// cannot publish further ticks.
    #[tokio::test]
    async fn test_disconnect_surfaces_dropped_teardown_sender_and_invalidates_generation() {
        let mut streamer = DynamicMarketStreamer::new(HashSet::new());
        let _ = streamer.status_tx.send_replace(true);
        let gen_before = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let signal = Arc::new(Notify::new());
        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(None);
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        *streamer.stopped_signal.write().await = Some(stopped_rx);

        // Drop `stopped_tx` without sending `Some(...)` once shutdown is signalled.
        let conn_task = tokio::spawn(async move {
            signal.notified().await;
            drop(stopped_tx);
        });

        let err = streamer
            .disconnect()
            .await
            .expect_err("dropped teardown sender must return a typed shutdown error");
        assert!(matches!(err, crate::error::AppError::WebSocketError(_)));
        assert_ne!(
            streamer.generation.load(Ordering::SeqCst),
            gen_before,
            "generation must be invalidated so surviving forwarders stop publishing"
        );
        assert!(!streamer.is_connected());
        conn_task.await.expect("mock connection task exited");
    }

    /// Regression for #135: `disconnect()` cancels an in-flight startup
    /// immediately without waiting for network login to finish.
    #[tokio::test]
    async fn test_disconnect_cancels_in_flight_startup_immediately() {
        let mut streamer = DynamicMarketStreamer::new(HashSet::new());
        let cancel = Arc::new(Notify::new());
        let gen_before = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *streamer.starting_cancel.lock().expect("lock") = Some((gen_before, Arc::clone(&cancel)));

        let waiter = tokio::spawn(async move { cancel.notified().await });

        tokio::time::timeout(Duration::from_secs(1), streamer.disconnect())
            .await
            .expect("disconnect must not block on an in-flight startup")
            .expect("disconnect succeeds");
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("in-flight startup must receive cancellation immediately")
            .expect("waiter joined");
        assert_ne!(streamer.generation.load(Ordering::SeqCst), gen_before);
    }

    /// Regression for #135: if another clone calls `disconnect()` between
    /// `stop_active_locked()` and `start_internal(Some(stopped_gen))`, the
    /// generation mismatch causes `start_internal` to abort cleanly without
    /// opening a new session.
    #[tokio::test]
    async fn test_start_internal_aborts_when_disconnect_advances_generation() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        streamer.epics.write().await.insert(TEST_EPIC.to_string());

        let (stopped_gen, _) = {
            let _lifecycle = streamer.lifecycle_lock.lock().await;
            streamer
                .stop_active_locked()
                .await
                .expect("stop_active_locked succeeds")
        };

        // Another clone calls disconnect() in the gap before start_internal().
        let mut clone = streamer.clone();
        clone.disconnect().await.expect("clone disconnect succeeds");

        // start_internal with the stale expected generation must abort cleanly
        // (no network I/O) and leave both `is_connected` and `starting_cancel`
        // cleared.
        streamer
            .start_internal(Some(stopped_gen))
            .await
            .expect("stale start_internal aborts cleanly");
        assert!(!streamer.is_connected());
        assert!(streamer.starting_cancel.lock().expect("lock").is_none());
    }

    /// Regression for #135: dropping a `StartingReservation` clears the slot
    /// when it still holds the matching generation and leaves a newer
    /// generation untouched.
    #[test]
    fn test_starting_reservation_drop_clears_matching_generation_only() {
        let slot: StartingCancelSlot = Arc::new(StdMutex::new(None));

        // Matching generation is cleared on drop.
        *slot.lock().expect("lock") = Some((1, Arc::new(Notify::new())));
        let reservation = StartingReservation {
            slot: Arc::clone(&slot),
            generation: 1,
        };
        drop(reservation);
        assert!(
            slot.lock().expect("lock").is_none(),
            "dropping a matching StartingReservation must clear the slot"
        );

        // Newer generation in the slot stays intact when an older guard drops.
        *slot.lock().expect("lock") = Some((2, Arc::new(Notify::new())));
        let stale_reservation = StartingReservation {
            slot: Arc::clone(&slot),
            generation: 1,
        };
        drop(stale_reservation);
        assert!(
            slot.lock()
                .expect("lock")
                .as_ref()
                .is_some_and(|(g, _)| *g == 2),
            "dropping an older StartingReservation must not clear a newer generation"
        );
    }

    /// Regression for #135: aborting a `disconnect()` future while teardown is
    /// still paused keeps the completion receiver stored so a subsequent
    /// `disconnect()` still waits for teardown to complete.
    #[tokio::test]
    async fn test_aborted_disconnect_preserves_teardown_wait_for_second_caller() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        let _ = streamer.status_tx.send_replace(true);

        let signal = Arc::new(Notify::new());
        let release_teardown = Arc::new(Notify::new());
        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(None);
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        *streamer.stopped_signal.write().await = Some(stopped_rx);

        let release = Arc::clone(&release_teardown);
        let teardown_task = tokio::spawn(async move {
            signal.notified().await;
            release.notified().await;
            let _ = stopped_tx.send(Some(ShutdownOutcome::Clean));
        });

        // First disconnect is aborted while teardown is still paused.
        let mut first = streamer.clone();
        let h1 = tokio::spawn(async move { first.disconnect().await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        h1.abort();
        let _ = h1.await;

        // Another clone calling start() before teardown finishes must also
        // wait instead of overwriting `stopped_signal`.
        let mut starter = streamer.clone();
        let mut h_start = tokio::spawn(async move { starter.start().await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut h_start)
                .await
                .is_err(),
            "start() from another clone must wait while prior teardown is still paused"
        );

        // Second disconnect must still wait until teardown actually finishes.
        let mut second = streamer.clone();
        let mut h2 = tokio::spawn(async move { second.disconnect().await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut h2)
                .await
                .is_err(),
            "second disconnect must wait while teardown is still paused"
        );

        release_teardown.notify_one();
        tokio::time::timeout(Duration::from_secs(2), h_start)
            .await
            .expect("start completes once teardown finishes")
            .expect("start task joined")
            .expect("start succeeds");
        tokio::time::timeout(Duration::from_secs(2), h2)
            .await
            .expect("second disconnect completes once teardown finishes")
            .expect("second disconnect task joined")
            .expect("second disconnect succeeds");
        assert!(streamer.stopped_signal.read().await.is_none());
        teardown_task.await.expect("teardown task exited");

        // When a prior session already ended on its own (`Some(Clean)` is
        // already stored), start() clears the stale receiver without waiting.
        let (done_tx, done_rx) = tokio::sync::watch::channel(Some(ShutdownOutcome::Clean));
        *streamer.stopped_signal.write().await = Some(done_rx);
        let mut restart = streamer.clone();
        tokio::time::timeout(Duration::from_millis(200), restart.start())
            .await
            .expect("start after self-ended session must not wait")
            .expect("start succeeds");
        assert!(streamer.stopped_signal.read().await.is_none());
        drop(done_tx);
    }

    /// Regression for #135: a failed transport close surfaces an error to the
    /// waiting `disconnect()` caller instead of silently succeeding.
    #[tokio::test]
    async fn test_disconnect_surfaces_failed_transport_close() {
        let mut streamer = DynamicMarketStreamer::new(HashSet::new());
        let _ = streamer.status_tx.send_replace(true);

        let signal = Arc::new(Notify::new());
        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(None);
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        *streamer.stopped_signal.write().await = Some(stopped_rx);

        let conn_task = tokio::spawn(async move {
            signal.notified().await;
            let _ = stopped_tx.send(Some(ShutdownOutcome::Failed("transport reset".to_string())));
        });

        let err = streamer
            .disconnect()
            .await
            .expect_err("failed transport close must return an error");
        assert!(
            matches!(err, crate::error::AppError::WebSocketError(ref msg) if msg.contains("transport reset")),
            "expected WebSocketError with transport failure detail, got {err:?}"
        );
        assert!(streamer.stopped_signal.read().await.is_none());
        conn_task.await.expect("mock connection task exited");
    }

    /// Regression for #135: a failed transport close during teardown is logged
    /// and does not abort `reconnect()` (so `add`/`remove` still proceed).
    #[tokio::test]
    async fn test_reconnect_continues_after_failed_transport_close() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        streamer.epics.write().await.insert(TEST_EPIC.to_string());
        let _ = streamer.status_tx.send_replace(true);
        let gen_before = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let signal = Arc::new(Notify::new());
        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(None);
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        *streamer.stopped_signal.write().await = Some(stopped_rx);

        let conn_task = tokio::spawn(async move {
            signal.notified().await;
            let _ = stopped_tx.send(Some(ShutdownOutcome::Failed("transport reset".to_string())));
        });

        // Removing the last EPIC triggers `reconnect()`, which waits for the
        // old task to finish, logs the close error, and continues into
        // `start_internal` (returning Ok(()) offline because no EPICs remain).
        streamer
            .remove(TEST_EPIC.to_string())
            .await
            .expect("failed close must not abort reconnect");

        assert!(streamer.get_epics().await.is_empty());
        assert!(streamer.stopped_signal.read().await.is_none());
        assert_ne!(streamer.generation.load(Ordering::SeqCst), gen_before);
        conn_task.await.expect("mock connection task exited");
    }

    #[tokio::test]
    async fn test_upstream_stream_closure_updates_observable_status_and_signals_shutdown() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        let mut status_rx = streamer.subscribe_status();
        let my_gen = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = streamer.status_tx.send_replace(true);
        assert!(streamer.is_connected());

        let (upstream_tx, upstream_rx) = tokio::sync::mpsc::unbounded_channel();
        let signal = Arc::new(Notify::new());
        let waiter = tokio::spawn({
            let signal = Arc::clone(&signal);
            async move { signal.notified().await }
        });

        let price_tx = streamer.price_tx.read().await;
        let forwarder = streamer
            .spawn_forwarder_with_tx(&price_tx, upstream_rx, Arc::clone(&signal), my_gen)
            .expect("forwarder spawned");
        drop(price_tx);

        // Dropping the upstream sender simulates an IG refusal/subscription close.
        drop(upstream_tx);

        tokio::time::timeout(Duration::from_secs(1), forwarder)
            .await
            .expect("forwarder exited promptly")
            .expect("forwarder joined");
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("shutdown signal fired on upstream closure")
            .expect("waiter joined");

        assert!(!streamer.is_connected());
        let _ = status_rx.changed().await;
        assert!(!*status_rx.borrow());
    }

    /// Regression: when the upstream `PRICE:` receiver is already closed
    /// before startup finishes activating the stream, publishing `true`
    /// before spawning the forwarder guarantees status watchers end on `false`
    /// even if the connection teardown task has not run yet.
    #[tokio::test]
    async fn test_already_closed_upstream_receiver_ends_disconnected() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        let mut status_rx = streamer.subscribe_status();
        let my_gen = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let (upstream_tx, upstream_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(upstream_tx);
        let signal = Arc::new(Notify::new());

        let price_tx = streamer.price_tx.read().await;
        let forwarder = streamer
            .activate_forwarder_with_tx(&price_tx, upstream_rx, Arc::clone(&signal), my_gen)
            .expect("forwarder spawned");
        drop(price_tx);

        tokio::time::timeout(Duration::from_secs(1), forwarder)
            .await
            .expect("forwarder exited promptly")
            .expect("forwarder joined");

        assert!(
            !streamer.is_connected(),
            "already-closed upstream receiver must end disconnected"
        );
        assert!(
            !*status_rx.borrow_and_update(),
            "status watcher must observe final false state"
        );
    }
}
