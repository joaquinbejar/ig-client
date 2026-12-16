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
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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
    /// Serializes `start`, `reconnect`, and `disconnect` across all clones so
    /// repeated or concurrent calls never spawn duplicate sessions or leak old
    /// shutdown handles.
    lifecycle_lock: Arc<Mutex<()>>,
    /// Monotonic connection generation. Bumped on every `start_internal`; a
    /// connection task only clears `is_connected` on exit if its captured
    /// generation is still current, so a superseded task tearing down its old
    /// connection cannot clobber the state of the newer one that replaced it.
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

        // If connected, shut the live connection down so data flow actually
        // stops. `reconnect` signals the current connection; `start_internal`
        // no-ops on the now-empty EPIC set, so nothing reconnects.
        let is_connected = *self.is_connected.read().await;
        if is_connected {
            self.reconnect().await?;
            // No new connection is started for an empty EPIC set, so make the
            // stopped state explicit and immediate instead of waiting for the
            // connection task to flip it asynchronously.
            *self.is_connected.write().await = false;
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
    /// Signals the active connection (if any) to shut down and waits up to
    /// [`SHUTDOWN_GRACE`] for its teardown handshake. Caller MUST hold
    /// `self.lifecycle_lock`.
    async fn stop_active_locked(&self) {
        let stopped = {
            let mut shutdown_lock = self.shutdown_signal.write().await;
            if let Some(signal) = shutdown_lock.take() {
                signal.notify_one();
            }
            let mut stopped_lock = self.stopped_signal.write().await;
            stopped_lock.take()
        };

        if let Some(mut stopped) = stopped
            && tokio::time::timeout(SHUTDOWN_GRACE, stopped.wait_for(|&done| done))
                .await
                .is_err()
        {
            warn!(
                grace_ms = SHUTDOWN_GRACE.as_millis(),
                "previous streaming connection did not confirm shutdown in time; continuing"
            );
        }
        *self.is_connected.write().await = false;
    }

    async fn reconnect(&self) -> Result<(), AppError> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        info!("Reconnecting with updated EPIC list...");

        self.stop_active_locked().await;

        // Start new connection if EPICs remain
        let epics = self.get_epics().await;
        if !epics.is_empty() {
            self.start_internal_locked().await?;
        }

        Ok(())
    }

    /// Internal method to start connection. Caller MUST hold `self.lifecycle_lock`.
    async fn start_internal_locked(&self) -> Result<(), AppError> {
        let epics = self.get_epics().await;

        if epics.is_empty() {
            warn!("No EPICs to subscribe to");
            return Ok(());
        }

        info!("Starting connection with {} EPICs", epics.len());

        // Claim a new connection generation. The task spawned below owns this
        // number; a later `start_internal_locked` bumps it, marking any earlier
        // task as superseded so it will not clobber `is_connected` or forward
        // duplicate ticks on teardown.
        let my_generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        // Create new client
        let mut new_client = StreamerClient::new().await?;

        // Subscribe to all EPICs
        let fields = self.fields.clone();
        let mut receiver = new_client.market_subscribe(epics.clone(), fields).await?;

        // Forward updates to the main channel. Guarded by generation so a
        // superseded forwarder can never emit duplicate ticks.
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

        // Mark as connected
        *self.is_connected.write().await = true;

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
        Ok(())
    }

    /// Starts the connection to the Lightstreamer server and subscribes to all initial EPICs.
    ///
    /// This method is idempotent when a connection is already active: repeated
    /// or concurrent calls across clones return `Ok(())` without spawning a
    /// duplicate session. Call [`disconnect`](Self::disconnect) first to force
    /// a fresh session.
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
        let _lifecycle = self.lifecycle_lock.lock().await;
        if *self.is_connected.read().await {
            debug!("DynamicMarketStreamer is already connected; ignoring duplicate start");
            return Ok(());
        }
        self.start_internal_locked().await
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
        self.stop_active_locked().await;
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
}
