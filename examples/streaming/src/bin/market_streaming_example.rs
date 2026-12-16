/******************************************************************************
   Author: Joaquín Béjar García
   Email: jb@taunais.com
   Date: 25/10/25
******************************************************************************/

//! Example demonstrating how to use the StreamerClient for real-time market data.
//!
//! This example shows how to subscribe to market data updates including
//! bid/offer prices, high/low, changes, and market state.

use ig_client::application::client::StreamerClient;
use ig_client::error::AppError;
use ig_client::model::streaming::StreamingPriceField;
use ig_client::prelude::setup_logger;
use std::collections::HashSet;
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), AppError> {
    // Initialize logging
    setup_logger();

    info!("Starting market streaming example...");

    // Create the streaming client
    let mut client = StreamerClient::new().await?;

    // Define the instruments to subscribe to
    let epics = vec![
        "OP.D.OTCBTCWK.114500C.IP".to_string(),
        "DO.D.OTCDETH.21.IP".to_string(),
        "OD.D.OTCWK3EUR.37.IP".to_string(),
    ];

    // Define which price fields we want to receive via `PRICE:{accountId}:{epic}`
    let fields = HashSet::from([
        StreamingPriceField::BidPrice1,
        StreamingPriceField::AskPrice1,
        StreamingPriceField::High,
        StreamingPriceField::Low,
        StreamingPriceField::MidOpen,
        StreamingPriceField::Timestamp,
        StreamingPriceField::DlgFlag,
    ]);

    // Set up the price subscription (non-blocking)
    info!(
        "Setting up price data subscription for {} instruments...",
        epics.len()
    );
    let mut receiver = client.price_subscribe(epics.clone(), fields).await?;

    // Spawn a task to handle incoming market data updates
    tokio::spawn(async move {
        while let Some(price_data) = receiver.recv().await {
            let epic = price_data.item_name.rsplit(':').next().unwrap_or("unknown");
            info!(
                epic,
                bid = ?price_data.fields.bid_price1,
                ask = ?price_data.fields.ask_price1,
                dealing_flag = ?price_data.fields.dealing_flag,
                timestamp = ?price_data.fields.timestamp,
                "Market update"
            );
        }
    });

    // Connect and maintain the connection
    // This will block until SIGINT/SIGTERM or connection failure
    info!("Connecting to Lightstreamer server...");
    info!(
        "Monitoring {} instruments. Press Ctrl+C to exit.",
        epics.len()
    );
    client.connect(None).await?;

    // Cleanup (only reached after graceful shutdown)
    info!("Market streaming example completed");
    Ok(())
}
