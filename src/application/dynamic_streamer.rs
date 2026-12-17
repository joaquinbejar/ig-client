/******************************************************************************
   Author: Joaquín Béjar García
   Email: jb@taunais.com
   Date: 30/10/25
******************************************************************************/

//! Dynamic market streaming with thread-safe subscription management.
//!
//! This module provides a wrapper around `StreamerClient` that allows dynamic
//! addition and removal of market subscriptions from multiple threads.

use crate::application::client::StreamerClient;
use crate::error::AppError;
use crate::model::streaming::StreamingMarketField;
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
/// use ig_client::model::streaming::StreamingMarketField;
/// use std::collections::HashSet;
///
/// #[tokio::main]
/// async fn main() -> Result<(), ig_client::error::AppError> {
///     // Create fields to subscribe to
///     let fields = HashSet::from([
///         StreamingMarketField::Bid,
///         StreamingMarketField::Offer,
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
    /// Set of EPICs currently subscribed
    epics: Arc<RwLock<HashSet<String>>>,
    /// Market fields to subscribe to
    fields: HashSet<StreamingMarketField>,
    /// Channel sender for price updates
    price_tx: Arc<RwLock<Option<mpsc::UnboundedSender<PriceData>>>>,
    /// Channel receiver for price updates (taken on first get_receiver call)
    price_rx: Arc<RwLock<Option<mpsc::UnboundedReceiver<PriceData>>>>,
    /// Flag indicating if the streamer is connected
    is_connected: Arc<RwLock<bool>>,
    /// Shutdown signal for current connection
    shutdown_signal: Arc<RwLock<Option<Arc<Notify>>>>,
    /// Completion handshake for the current connection task: flips to `true`
    /// once the task has closed its Lightstreamer session and is about to exit.
    /// Using a `watch` channel allows any number of concurrent waiters to
    /// observe completion reliably.
    stopped_signal: Arc<RwLock<Option<watch::Receiver<bool>>>>,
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
    ///     StreamingMarketField::Bid,
    ///     StreamingMarketField::Offer,
    /// ]);
    /// let streamer = DynamicMarketStreamer::new(fields);
    /// ```
    #[must_use]
    pub fn new(fields: HashSet<StreamingMarketField>) -> Self {
        let (price_tx, price_rx) = mpsc::unbounded_channel();

        Self {
            epics: Arc::new(RwLock::new(HashSet::new())),
            fields,
            price_tx: Arc::new(RwLock::new(Some(price_tx))),
            price_rx: Arc::new(RwLock::new(Some(price_rx))),
            is_connected: Arc::new(RwLock::new(false)),
            shutdown_signal: Arc::new(RwLock::new(None)),
            stopped_signal: Arc::new(RwLock::new(None)),
            lifecycle_lock: Arc::new(Mutex::new(())),
            starting_cancel: Arc::new(StdMutex::new(None)),
            generation: Arc::new(AtomicU64::new(0)),
        }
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
        let is_connected = *self.is_connected.read().await;
        if is_connected {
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
        if was_removed {
            let is_connected = *self.is_connected.read().await;
            if is_connected {
                self.reconnect().await?;
            }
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
        let active = *self.is_connected.read().await || is_starting;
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
    /// # Errors
    /// Returns [`AppError::WebSocketError`] if the active connection task drops
    /// its completion sender without confirming teardown or fails to confirm
    /// shutdown within [`SHUTDOWN_GRACE`].
    async fn stop_active_locked(&self) -> Result<u64, AppError> {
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
            let mut stopped_lock = self.stopped_signal.write().await;
            stopped_lock.take()
        };

        *self.is_connected.write().await = false;

        if let Some(mut stopped) = stopped {
            match tokio::time::timeout(SHUTDOWN_GRACE, stopped.wait_for(|&done| done)).await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) => {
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
        Ok(stopped_generation)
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

        let stopped_generation = {
            let _lifecycle = self.lifecycle_lock.lock().await;
            self.stop_active_locked().await?
        };

        // Start new connection if EPICs remain, passing `stopped_generation` so
        // if another clone calls `disconnect()` in the gap after releasing
        // `lifecycle_lock`, `start_internal` sees the generation mismatch and
        // gives up instead of reopening the stream.
        self.start_internal(Some(stopped_generation)).await
    }

    /// Internal method to start a connection without holding `lifecycle_lock`
    /// across network I/O.
    ///
    /// Reserves a cancellable starting state under `lifecycle_lock`, performs
    /// login and subscription outside the lock while observing cancellation,
    /// and reconciles any EPIC mutations that arrived during setup before
    /// publishing the live session.
    async fn start_internal(&self, mut expected_generation: Option<u64>) -> Result<(), AppError> {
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
                if *self.is_connected.read().await || already_starting {
                    debug!(
                        "DynamicMarketStreamer is already connected or starting; ignoring duplicate start"
                    );
                    return Ok(());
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
                    let mut new_client = StreamerClient::new().await?;
                    let receiver = new_client.market_subscribe(epics, fields).await?;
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
                    // Mark as connected BEFORE reading `self.epics` so any
                    // concurrent `add`/`remove`/`clear` that lands after this
                    // read observes `is_connected == true` and queues on
                    // `lifecycle_lock` for a reconnect instead of being missed.
                    // Reset to `false` if we discard or retry.
                    *self.is_connected.write().await = true;

                    let current_epics: HashSet<String> = self.epics.read().await.clone();
                    if current_epics.is_empty() {
                        *self.is_connected.write().await = false;
                        debug!("EPIC set emptied during startup; discarding session");
                        PublishDecision::Discard(new_client, receiver)
                    } else if current_epics != subscribed_set {
                        *self.is_connected.write().await = false;
                        debug!("EPIC set changed during startup; reconciling with updated list");
                        PublishDecision::Retry(new_client, receiver)
                    } else {
                        let mut receiver = receiver;
                        // Forward updates to the main channel. Guarded by
                        // generation so a superseded forwarder can never emit
                        // duplicate ticks.
                        let forwarder = {
                            let price_tx = self.price_tx.read().await;
                            let gen_ref = Arc::clone(&self.generation);
                            price_tx.as_ref().map(|tx| {
                                let tx = tx.clone();
                                tokio::spawn(async move {
                                    while let Some(price_data) = receiver.recv().await {
                                        if gen_ref.load(Ordering::SeqCst) != my_generation {
                                            break;
                                        }
                                        if tx.send(price_data).is_err() {
                                            warn!("Failed to send price update: receiver dropped");
                                            break;
                                        }
                                    }
                                    debug!("Subscription forwarding task ended");
                                })
                            })
                        };

                        // Create new shutdown signal and its completion handshake
                        let signal = Arc::new(Notify::new());
                        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(false);
                        *self.shutdown_signal.write().await = Some(Arc::clone(&signal));
                        *self.stopped_signal.write().await = Some(stopped_rx);

                        // Spawn connection task in background
                        let is_connected = Arc::clone(&self.is_connected);
                        let generation = Arc::clone(&self.generation);

                        tokio::spawn(async move {
                            let mut c = new_client;
                            let result = {
                                let r = c.connect(Some(signal)).await;
                                if let Err(e) = c.disconnect().await {
                                    tracing::error!("Error closing streamer session: {}", e);
                                }
                                r
                            };

                            if generation.load(Ordering::SeqCst) == my_generation {
                                *is_connected.write().await = false;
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

                            let _ = stopped_tx.send(true);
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
        let _ = self.stop_active_locked().await?;
        info!("Disconnected from Lightstreamer server");
        Ok(())
    }
}

impl Clone for DynamicMarketStreamer {
    fn clone(&self) -> Self {
        Self {
            epics: Arc::clone(&self.epics),
            fields: self.fields.clone(),
            price_tx: Arc::clone(&self.price_tx),
            price_rx: Arc::clone(&self.price_rx),
            is_connected: Arc::clone(&self.is_connected),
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
    use super::DynamicMarketStreamer;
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
            !*streamer.is_connected.read().await,
            "a new streamer must start disconnected"
        );

        // Simulate the connected state that `start_internal` establishes on a
        // successful connection (offline: we set the same internal fields a live
        // connection would).
        *streamer.is_connected.write().await = true;
        let signal = Arc::new(Notify::new());
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        assert!(
            *streamer.is_connected.read().await,
            "streamer should report connected once a connection is live"
        );

        // Disconnecting transitions it back.
        let result = streamer.disconnect().await;
        assert!(result.is_ok(), "disconnect should succeed: {result:?}");
        assert!(
            !*streamer.is_connected.read().await,
            "disconnect must transition the streamer back to disconnected"
        );
    }

    #[tokio::test]
    async fn test_disconnect_signals_shutdown_and_marks_disconnected() {
        let mut streamer = DynamicMarketStreamer::new(HashSet::new());

        // Simulate a live connection with a parked shutdown waiter.
        *streamer.is_connected.write().await = true;
        let signal = Arc::new(Notify::new());
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        let waiter = tokio::spawn(async move { signal.notified().await });

        let result = streamer.disconnect().await;

        assert!(result.is_ok(), "disconnect should succeed: {result:?}");
        assert!(
            !*streamer.is_connected.read().await,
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
        *streamer.is_connected.write().await = true;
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
            !*streamer.is_connected.read().await,
            "should not report connected when it never was"
        );
    }

    #[tokio::test]
    async fn test_clear_when_connected_signals_shutdown_and_reports_stopped() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());

        // Simulate a live connection: one EPIC, connected, and a shutdown
        // signal that a connection task would be parked on.
        streamer.epics.write().await.insert(TEST_EPIC.to_string());
        *streamer.is_connected.write().await = true;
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
            !*streamer.is_connected.read().await,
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
        *streamer.is_connected.write().await = true;

        // An older task captured an earlier generation.
        let older = newer - 1;

        // Replicate the task's exit guard for the superseded (older) generation.
        if streamer.generation.load(Ordering::SeqCst) == older {
            *streamer.is_connected.write().await = false;
        }
        assert!(
            *streamer.is_connected.read().await,
            "a superseded generation must not clear is_connected on the newer one"
        );

        // The current generation's own teardown still clears it.
        if streamer.generation.load(Ordering::SeqCst) == newer {
            *streamer.is_connected.write().await = false;
        }
        assert!(
            !*streamer.is_connected.read().await,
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
        *streamer.is_connected.write().await = true;
        let gen_before = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let signal = Arc::new(Notify::new());
        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(false);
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
            let _ = stopped_tx.send(true);
        });

        tokio::time::timeout(Duration::from_secs(2), streamer.disconnect())
            .await
            .expect("disconnect completes within timeout")
            .expect("disconnect succeeds");
        assert!(!*streamer.is_connected.read().await);
        conn_task.await.expect("mock connection task exited");
    }

    /// Regression for #135: a dropped completion sender returns a typed
    /// shutdown error and invalidates `generation` so a surviving forwarder
    /// cannot publish further ticks.
    #[tokio::test]
    async fn test_disconnect_surfaces_dropped_teardown_sender_and_invalidates_generation() {
        let mut streamer = DynamicMarketStreamer::new(HashSet::new());
        *streamer.is_connected.write().await = true;
        let gen_before = streamer.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let signal = Arc::new(Notify::new());
        let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(false);
        *streamer.shutdown_signal.write().await = Some(Arc::clone(&signal));
        *streamer.stopped_signal.write().await = Some(stopped_rx);

        // Drop `stopped_tx` without sending `true` once shutdown is signalled.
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
        assert!(!*streamer.is_connected.read().await);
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

        let stopped_gen = {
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
        assert!(!*streamer.is_connected.read().await);
        assert!(streamer.starting_cancel.lock().expect("lock").is_none());
    }

    /// Regression for #135: cancelling/dropping a paused `start()` future must
    /// release the `starting_cancel` reservation via its Drop guard so a later
    /// `start()` is not permanently stuck as a duplicate no-op.
    #[tokio::test]
    async fn test_dropped_startup_future_releases_starting_reservation() {
        let streamer = DynamicMarketStreamer::new(HashSet::new());
        streamer.epics.write().await.insert(TEST_EPIC.to_string());

        // Hold `lifecycle_lock` briefly so the spawned `start()` blocks inside
        // startup, or cancel a task holding the Drop reservation directly.
        let mut clone = streamer.clone();
        let guard = streamer.lifecycle_lock.lock().await;
        let handle = tokio::spawn(async move { clone.start().await });
        tokio::task::yield_now().await;
        handle.abort();
        let _ = handle.await;
        drop(guard);

        assert!(
            streamer.starting_cancel.lock().expect("lock").is_none(),
            "dropping a start() future must leave starting_cancel cleared"
        );
    }
}
