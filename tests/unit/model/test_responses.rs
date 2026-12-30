use chrono::{Duration, Utc};
use ig_client::model::responses::*;
use ig_client::presentation::account::{
    Position, PositionDetails, PositionMarket, WorkingOrderData,
};
use ig_client::presentation::instrument::InstrumentType;
use ig_client::presentation::market::*;
use ig_client::presentation::order::{Direction, Status};

fn json_value<T: serde::Serialize>(v: &T) -> serde_json::Value {
    serde_json::to_value(v).unwrap()
}

#[test]
fn dbentry_from_marketnode_and_marketdata() {
    // Build basic MarketData
    let md = MarketData {
        epic: "CS.D.EURUSD.TODAY.IP".to_string(),
        instrument_name: "EUR/USD".to_string(),
        instrument_type: InstrumentType::Currencies,
        expiry: "-".to_string(),
        high_limit_price: None,
        low_limit_price: None,
        market_status: "TRADEABLE".to_string(),
        net_change: Some(0.12),
        percentage_change: Some(0.01),
        update_time: Some("12:00".to_string()),
        update_time_utc: Some("11:00".to_string()),
        bid: Some(1.1),
        offer: Some(1.2),
        ..Default::default()
    };

    // From MarketData
    let entry_from_md: DBEntryResponse = DBEntryResponse::from(md.clone());
    assert_eq!(entry_from_md.epic, md.epic);
    assert_eq!(entry_from_md.name, md.instrument_name);
    assert_eq!(entry_from_md.instrument_type, md.instrument_type);
    assert_eq!(entry_from_md.exchange, "IG");
    assert_eq!(entry_from_md.expiry, md.expiry);
    assert_eq!(entry_from_md.symbol, "EURUSD");
    // last_update is now-ish
    let now = Utc::now();
    assert!(entry_from_md.last_update <= now);
    assert!(entry_from_md.last_update >= now - Duration::seconds(10));

    // From &MarketData
    let entry_from_md_ref: DBEntryResponse = DBEntryResponse::from(&md);
    assert_eq!(entry_from_md_ref.epic, md.epic);

    // From MarketNode (takes first market)
    let node = MarketNode {
        id: "root".into(),
        name: "Root".into(),
        children: vec![],
        markets: vec![md.clone()],
    };
    let entry_from_node: DBEntryResponse = DBEntryResponse::from(node.clone());
    assert_eq!(entry_from_node.epic, md.epic);
    // From &MarketNode
    let entry_from_node_ref: DBEntryResponse = DBEntryResponse::from(&node);
    assert_eq!(entry_from_node_ref.name, md.instrument_name);
}

#[test]
fn multiple_market_details_response_helpers_and_display() {
    let instrument = Instrument {
        epic: "IX.D.DAX.IFD.IP".into(),
        name: "Germany 40 Cash".into(),
        expiry: "-".into(),
        contract_size: "10".into(),
        lot_size: Some(1.0),
        high_limit_price: None,
        low_limit_price: None,
        margin_factor: None,
        margin_factor_unit: None,
        currencies: None,
        value_of_one_pip: "1".into(),
        instrument_type: Some(InstrumentType::Indices),
        expiry_details: None,
        slippage_factor: None,
        limited_risk_premium: None,
        news_code: None,
        chart_code: None,
        streaming_prices_available: None,
    };
    let snapshot = MarketSnapshot {
        market_status: "TRADEABLE".into(),
        net_change: Some(10.0),
        percentage_change: Some(0.5),
        update_time: Some("12:34".into()),
        delay_time: Some(0),
        bid: Some(18000.0),
        offer: Some(18001.0),
        high: Some(18100.0),
        low: Some(17900.0),
        binary_odds: None,
        decimal_places_factor: Some(2),
        scaling_factor: Some(1),
        controlled_risk_extra_spread: None,
    };
    let dealing_rules = DealingRules {
        min_step_distance: Some(StepDistance {
            unit: Some(StepUnit::Points),
            value: Some(1.0),
        }),
        min_deal_size: Some(StepDistance {
            unit: Some(StepUnit::Points),
            value: Some(1.0),
        }),
        min_controlled_risk_stop_distance: Some(StepDistance {
            unit: Some(StepUnit::Points),
            value: Some(5.0),
        }),
        min_normal_stop_or_limit_distance: Some(StepDistance {
            unit: Some(StepUnit::Points),
            value: Some(1.0),
        }),
        max_stop_or_limit_distance: Some(StepDistance {
            unit: Some(StepUnit::Points),
            value: Some(1000.0),
        }),
        controlled_risk_spacing: Some(StepDistance {
            unit: Some(StepUnit::Points),
            value: Some(1.0),
        }),
        market_order_preference: "AVAILABLE_DEFAULT_OFF".into(),
        trailing_stops_preference: "AVAILABLE_DEFAULT_OFF".into(),
        max_deal_size: Some(100.0),
    };
    let details = MarketDetails {
        instrument,
        snapshot,
        dealing_rules,
    };
    let resp = MultipleMarketDetailsResponse {
        market_details: vec![details.clone()],
    };

    assert_eq!(resp.len(), 1);
    assert!(!resp.is_empty());
    assert_eq!(resp.market_details().len(), 1);
    assert_eq!(resp.iter().count(), 1);

    let s = format!("{}", resp);
    assert!(s.contains("INSTRUMENT NAME"));
    assert!(s.contains("EPIC"));
    assert!(s.contains("HIGH/LOW"));
    assert!(s.contains("Germany 40 Cash"));
    assert!(s.contains("IX.D.DAX.IFD.IP"));
}

#[test]
fn historical_prices_response_helpers_and_display() {
    let p1 = HistoricalPrice {
        snapshot_time: "2025-10-19T10:00:00".into(),
        snapshot_time_utc: Some("2025-10-19T09:00:00".into()),
        open_price: PricePoint {
            bid: Some(1.1234),
            ask: Some(1.1236),
            last_traded: None,
        },
        high_price: PricePoint {
            bid: Some(1.1240),
            ask: Some(1.1242),
            last_traded: None,
        },
        low_price: PricePoint {
            bid: Some(1.1220),
            ask: Some(1.1222),
            last_traded: None,
        },
        close_price: PricePoint {
            bid: Some(1.1230),
            ask: Some(1.1232),
            last_traded: None,
        },
        last_traded_volume: Some(100),
    };
    let p2 = HistoricalPrice {
        snapshot_time: "2025-10-19T10:01:00".into(),
        snapshot_time_utc: None,
        open_price: PricePoint {
            bid: Some(1.2234),
            ask: Some(1.2236),
            last_traded: None,
        },
        high_price: PricePoint {
            bid: Some(1.2240),
            ask: Some(1.2242),
            last_traded: None,
        },
        low_price: PricePoint {
            bid: Some(1.2220),
            ask: Some(1.2222),
            last_traded: None,
        },
        close_price: PricePoint {
            bid: Some(1.2230),
            ask: Some(1.2232),
            last_traded: None,
        },
        last_traded_volume: None,
    };
    let resp = HistoricalPricesResponse {
        prices: vec![p1.clone(), p2.clone()],
        instrument_type: InstrumentType::Currencies,
        allowance: Some(PriceAllowance {
            remaining_allowance: 99,
            total_allowance: 1000,
            allowance_expiry: 60,
        }),
    };

    assert_eq!(resp.len(), 2);
    assert!(!resp.is_empty());
    assert_eq!(resp.prices().len(), 2);
    assert_eq!(resp.iter().count(), 2);

    let s = format!("{}", resp);
    assert!(s.contains("SNAPSHOT TIME"));
    assert!(s.contains("OPEN BID"));
    assert!(s.contains("1.1234"));
    assert!(s.contains("1.2232"));
    assert!(s.contains("Total price points: 2"));
    assert!(s.contains("Instrument type:"));
    assert!(s.contains("CURRENCIES"));
    assert!(s.contains("Remaining allowance: 99"));
}

#[test]
fn market_search_response_helpers_and_display() {
    let m1 = MarketData {
        epic: "IX.D.DAX.IFD.IP".into(),
        instrument_name: "Germany 40 Cash".into(),
        instrument_type: InstrumentType::Indices,
        expiry: "-".into(),
        high_limit_price: None,
        low_limit_price: None,
        market_status: "TRADEABLE".into(),
        net_change: Some(10.0),
        percentage_change: Some(0.5),
        update_time: Some("12:34".into()),
        update_time_utc: Some("11:34".into()),
        bid: Some(18000.0),
        offer: Some(18001.0),
        ..Default::default()
    };
    let m2 = MarketData {
        instrument_name: "EUR/USD".into(),
        epic: "CS.D.EURUSD.TODAY.IP".into(),
        instrument_type: InstrumentType::Currencies,
        expiry: "-".into(),
        high_limit_price: None,
        low_limit_price: None,
        market_status: "TRADEABLE".into(),
        net_change: Some(0.1),
        percentage_change: Some(0.01),
        update_time: Some("12:35".into()),
        update_time_utc: Some("11:35".into()),
        bid: Some(1.1),
        offer: Some(1.2),
        ..Default::default()
    };
    let resp = MarketSearchResponse {
        markets: vec![m1, m2],
    };

    assert_eq!(resp.len(), 2);
    assert!(!resp.is_empty());
    assert_eq!(resp.markets().len(), 2);
    assert_eq!(resp.iter().count(), 2);

    let s = format!("{}", resp);
    assert!(s.contains("INSTRUMENT NAME"));
    assert!(s.contains("EPIC"));
    assert!(s.contains("TYPE"));
    assert!(s.contains("Total markets found: 2"));
}

#[test]
fn market_navigation_response_deserializes_null_as_empty() {
    let json = r#"{
        "nodes": null,
        "markets": null
    }"#;
    let resp: MarketNavigationResponse = serde_json::from_str(json).unwrap();
    assert!(resp.nodes.is_empty());
    assert!(resp.markets.is_empty());
}

#[test]
fn positions_response_compact_by_epic_merges_positions() {
    // Two positions for the same epic with opposite directions
    // Build a complete PositionMarket as the struct has many required fields
    let pm = PositionMarket {
        instrument_name: "Germany 40".into(),
        expiry: "-".into(),
        epic: "IX.D.DAX.IFD.IP".into(),
        instrument_type: InstrumentType::Indices,
        lot_size: 1.0,
        high: Some(100.0),
        low: Some(90.0),
        percentage_change: 0.0,
        net_change: 0.0,
        bid: Some(95.0),
        offer: Some(96.0),
        update_time: "10:00:00".into(),
        update_time_utc: "08:00:00".into(),
        delay_time: 0,
        streaming_prices_available: true,
        market_status: MarketState::Tradeable,
        scaling_factor: 1,
    };

    let pos_a = Position {
        position: PositionDetails {
            contract_size: Some(10.0),
            created_date: "2025-10-19T10:00:00".into(),
            created_date_utc: Some("2025-10-19T08:00:00Z".into()),
            deal_id: "D1".into(),
            deal_reference: "R1".into(),
            direction: Direction::Buy,
            limit_level: Some(100.0),
            level: 50.0,
            size: 5.0,
            stop_level: None,
            trailing_step: None,
            trailing_stop_distance: None,
            currency: "EUR".into(),
            controlled_risk: false,
            limited_risk_premium: None,
        },
        market: pm.clone(),
        pnl: Some(10.0),
    };

    let pos_b = Position {
        position: PositionDetails {
            contract_size: Some(6.0),
            created_date: "2025-10-19T10:05:00".into(),
            created_date_utc: Some("2025-10-19T08:05:00Z".into()),
            deal_id: "D2".into(),
            deal_reference: "R2".into(),
            direction: Direction::Sell,
            limit_level: None,
            level: 60.0,
            size: 3.0,
            stop_level: Some(90.0),
            trailing_step: None,
            trailing_stop_distance: None,
            currency: "EUR".into(),
            controlled_risk: false,
            limited_risk_premium: None,
        },
        market: pm.clone(),
        pnl: Some(-4.0),
    };

    let merged = PositionsResponse::compact_by_epic(vec![pos_a, pos_b]);
    assert_eq!(merged.len(), 1);
    let m = &merged[0];
    assert_eq!(m.market.epic, "IX.D.DAX.IFD.IP");
    // Opposite directions => abs differences
    assert_eq!(m.position.contract_size, Some(4.0));
    assert_eq!(m.position.size, 2.0);
    // Level averaged
    assert!((m.position.level - 55.0).abs() < 1e-9);
    // PnL added
    assert_eq!(m.pnl, Some(6.0));
}

#[test]
fn position_market_deserializes_typed_instrument_type_and_market_status() {
    // Captured `market` object from a GET /positions (v2) response.
    let json = r#"{
        "instrumentName": "Germany 40 Cash (€1)",
        "expiry": "-",
        "epic": "IX.D.DAX.IFD.IP",
        "instrumentType": "INDICES",
        "lotSize": 1.0,
        "high": 15900.0,
        "low": 15800.0,
        "percentageChange": 0.35,
        "netChange": 55.0,
        "bid": 15850.0,
        "offer": 15851.0,
        "updateTime": "10:00:00",
        "updateTimeUTC": "08:00:00",
        "delayTime": 0,
        "streamingPricesAvailable": true,
        "marketStatus": "TRADEABLE",
        "scalingFactor": 1
    }"#;

    let pm: PositionMarket = serde_json::from_str(json).expect("valid positions market payload");
    assert_eq!(pm.instrument_type, InstrumentType::Indices);
    assert_eq!(pm.market_status, MarketState::Tradeable);

    // Round-trip: re-serialize and re-parse yields the same typed values.
    let round: PositionMarket =
        serde_json::from_value(json_value(&pm)).expect("round-trip positions market");
    assert_eq!(round.instrument_type, InstrumentType::Indices);
    assert_eq!(round.market_status, MarketState::Tradeable);
    assert_eq!(round.epic, "IX.D.DAX.IFD.IP");
}

#[test]
fn order_confirmation_response_deserialize_status_and_fields() {
    // Status can be null -> should become default (Open)
    let json_null = r#"{
        "date": "2025-10-19T10:00:00",
        "status": null,
        "reason": null,
        "dealId": null,
        "dealReference": "REF123",
        "dealStatus": null,
        "epic": null,
        "expiry": null,
        "guaranteedStop": null,
        "level": 1.234,
        "limitDistance": null,
        "limitLevel": null,
        "size": 1.0,
        "stopDistance": null,
        "stopLevel": null,
        "trailingStop": null,
        "direction": "BUY"
    }"#;
    let r1: OrderConfirmationResponse = serde_json::from_str(json_null).unwrap();
    assert_eq!(r1.status, Status::Open);
    assert_eq!(r1.deal_reference, "REF123");
    assert_eq!(r1.direction, Some(Direction::Buy));

    // Non-null status maps correctly
    let json_ok = r#"{
        "date": "2025-10-19T10:00:00",
        "status": "ACCEPTED",
        "reason": null,
        "dealId": "D1",
        "dealReference": "R1",
        "dealStatus": "ACCEPTED",
        "epic": "CS.D.EURUSD.TODAY.IP",
        "expiry": "-",
        "guaranteedStop": false,
        "level": 1.0,
        "limitDistance": null,
        "limitLevel": null,
        "size": 1.0,
        "stopDistance": null,
        "stopLevel": null,
        "trailingStop": false,
        "direction": "SELL"
    }"#;
    let r2: OrderConfirmationResponse = serde_json::from_str(json_ok).unwrap();
    assert_eq!(r2.status, Status::Accepted);
    assert_eq!(r2.direction, Some(Direction::Sell));
}

#[test]
fn order_confirmation_response_captures_affected_deals_profit_and_deal_status() {
    // Realistic DealConfirmation payload from GET /confirms/{dealReference} for a
    // closing order that partially matched two open deals. Deal ids are fake.
    let json = r#"{
        "date": "2025-10-19T10:15:30.123",
        "status": "CLOSED",
        "reason": "SUCCESS",
        "dealId": "DIAAAABBBBCCCC1",
        "dealReference": "TEST_REF_0001",
        "dealStatus": "ACCEPTED",
        "epic": "CS.D.EURUSD.CFD.IP",
        "expiry": "-",
        "guaranteedStop": false,
        "level": 1.10256,
        "limitDistance": null,
        "limitLevel": null,
        "size": 2.0,
        "stopDistance": null,
        "stopLevel": null,
        "trailingStop": false,
        "direction": "SELL",
        "affectedDeals": [
            { "dealId": "DIAAAABBBBCCCC2", "status": "FULLY_CLOSED" },
            { "dealId": "DIAAAABBBBCCCC3", "status": "PARTIALLY_CLOSED" }
        ],
        "profit": 12.5,
        "profitCurrency": "GBP"
    }"#;

    let conf: OrderConfirmationResponse = serde_json::from_str(json).expect("deserialize failed");
    assert_eq!(conf.deal_status, Some(DealStatus::Accepted));
    assert_eq!(conf.profit, Some(12.5));
    assert_eq!(conf.profit_currency.as_deref(), Some("GBP"));
    assert_eq!(conf.affected_deals.len(), 2);
    assert_eq!(conf.affected_deals[0].deal_id, "DIAAAABBBBCCCC2");
    assert_eq!(conf.affected_deals[0].status, "FULLY_CLOSED");
    assert_eq!(conf.affected_deals[1].deal_id, "DIAAAABBBBCCCC3");
    assert_eq!(conf.affected_deals[1].status, "PARTIALLY_CLOSED");

    // Round-trip leg: compare structs, not JSON text.
    let out = serde_json::to_string(&conf).expect("serialize failed");
    let reparsed: OrderConfirmationResponse =
        serde_json::from_str(&out).expect("re-deserialize failed");
    assert_eq!(reparsed.deal_status, Some(DealStatus::Accepted));
    assert_eq!(reparsed.profit, Some(12.5));
    assert_eq!(reparsed.profit_currency.as_deref(), Some("GBP"));
    assert_eq!(reparsed.affected_deals.len(), 2);
    assert_eq!(reparsed.affected_deals, conf.affected_deals);
}

#[test]
fn order_confirmation_response_rejected_deal_status_and_absent_new_fields() {
    // Minimal rejected confirmation: no affectedDeals / profit / profitCurrency.
    let json = r#"{
        "date": "2025-10-19T10:16:00",
        "status": "REJECTED",
        "reason": "INSUFFICIENT_FUNDS",
        "dealId": "DIAAAABBBBCCCC9",
        "dealReference": "TEST_REF_0002",
        "dealStatus": "REJECTED",
        "epic": "CS.D.EURUSD.CFD.IP",
        "direction": "BUY"
    }"#;

    let conf: OrderConfirmationResponse = serde_json::from_str(json).expect("deserialize failed");
    assert_eq!(conf.deal_status, Some(DealStatus::Rejected));
    assert_eq!(conf.status, Status::Rejected);
    assert!(conf.affected_deals.is_empty());
    assert!(conf.profit.is_none());
    assert!(conf.profit_currency.is_none());
}

#[test]
fn simple_deal_reference_responses_serde_field_names() {
    let c = CreateOrderResponse {
        deal_reference: "ABC".into(),
    };
    let j = json_value(&c);
    assert_eq!(j.get("dealReference").unwrap(), "ABC");

    let u = UpdatePositionResponse {
        deal_reference: "U1".into(),
    };
    let j = json_value(&u);
    assert_eq!(j.get("dealReference").unwrap(), "U1");

    let w = CreateWorkingOrderResponse {
        deal_reference: "W1".into(),
    };
    let j = json_value(&w);
    assert_eq!(j.get("dealReference").unwrap(), "W1");

    let x = ClosePositionResponse {
        deal_reference: "X1".into(),
    };
    let j = json_value(&x);
    assert_eq!(j.get("dealReference").unwrap(), "X1");
}

#[test]
fn test_position_and_expiry_optional_fields_absent_or_null() {
    use ig_client::presentation::account::Position;
    use ig_client::presentation::market::ExpiryDetails;
    let market = serde_json::json!({
        "instrumentName": "US 500", "expiry": "DEC-26", "epic": "OP.D.SPX.IP",
        "instrumentType": "OPT_INDICES", "lotSize": 1.0, "high": null, "low": null,
        "percentageChange": 0.0, "netChange": 0.0, "bid": null, "offer": null,
        "updateTime": "17:13:53", "updateTimeUTC": "17:13:53", "delayTime": 0,
        "streamingPricesAvailable": true, "marketStatus": "TRADEABLE", "scalingFactor": 1
    });
    let base = serde_json::json!({
        "createdDate": "2025/10/30 17:13:53:000", "dealId": "D1", "dealReference": "R1",
        "direction": "BUY", "limitLevel": null, "level": 10.5, "size": 2.0,
        "stopLevel": null, "trailingStep": null, "trailingStopDistance": null,
        "currency": "USD", "controlledRisk": false, "limitedRiskPremium": null
    });
    let absent: Position =
        serde_json::from_value(serde_json::json!({"position": base, "market": market}))
            .expect("absent fields must deserialize");
    assert!(absent.position.contract_size.is_none());
    assert!(absent.position.created_date_utc.is_none());
    let mut null_fields = base.clone();
    null_fields["contractSize"] = serde_json::Value::Null;
    null_fields["createdDateUTC"] = serde_json::Value::Null;
    let nulls: Position =
        serde_json::from_value(serde_json::json!({"position": null_fields, "market": market}))
            .expect("null fields must deserialize");
    assert!(nulls.position.contract_size.is_none());
    assert!(nulls.position.created_date_utc.is_none());
    let absent: ExpiryDetails = serde_json::from_value(serde_json::json!({})).expect("absent");
    assert!(absent.last_dealing_date.is_none());
    let null: ExpiryDetails =
        serde_json::from_value(serde_json::json!({"lastDealingDate": null})).expect("null");
    assert!(null.last_dealing_date.is_none());
}

// Issue #125: one position whose `market` block has null, absent or odd
// fields must not make the whole `GET /positions` response undecodable.
// The raw body of the observed incident was not captured, so the fixture
// covers every formerly strict field of the block.

/// Asserts the documented null / absent defaults of a position or working
/// order market block (`PositionMarket` or `AccountMarketData`).
macro_rules! assert_market_defaults {
    ($m:expr) => {{
        let m = $m;
        assert_eq!(m.lot_size, 0.0);
        assert_eq!(m.percentage_change, 0.0);
        assert_eq!(m.net_change, 0.0);
        assert_eq!(m.update_time, "");
        assert_eq!(m.update_time_utc, "");
        assert_eq!(m.delay_time, 0);
        assert!(!m.streaming_prices_available);
        assert_eq!(m.market_status, MarketState::Offline);
        assert_eq!(m.scaling_factor, 1);
    }};
}

#[test]
fn test_positions_response_market_null_absent_and_odd_fields_decodes_whole_response() {
    let json = include_str!("../../fixtures/positions_market_null_fields.json");
    let resp: PositionsResponse = serde_json::from_str(json).expect("deserialize failed");
    assert_eq!(resp.positions.len(), 6);

    // Healthy positions around the odd ones are intact.
    let first = &resp.positions[0];
    assert_eq!(first.position.deal_id, "DIAAAAHEALTHY1");
    assert_eq!(first.market.epic, "DO.D.SHAREA.4.IP");
    assert_eq!(first.market.instrument_type, InstrumentType::OptShares);
    assert_eq!(first.market.lot_size, 1.0);
    assert_eq!(first.market.percentage_change, 1.25);
    assert_eq!(first.market.net_change, 0.15);
    assert_eq!(first.market.update_time, "14:30:00");
    assert_eq!(first.market.market_status, MarketState::Tradeable);
    assert!(first.market.streaming_prices_available);
    assert_eq!(first.market.scaling_factor, 1);
    let last = &resp.positions[5];
    assert_eq!(last.position.deal_id, "DIAAAAHEALTHY2");
    assert_eq!(last.position.direction, Direction::Sell);
    assert_eq!(last.position.size, 3.0);
    assert_eq!(last.market.instrument_type, InstrumentType::Indices);

    // Every strict field null: documented defaults; position details untouched.
    let nulls = &resp.positions[1];
    assert_eq!(nulls.position.deal_id, "DIAAAANULLS01");
    assert_eq!(nulls.position.size, 2.0);
    assert_eq!(nulls.position.level, 3.4);
    assert_eq!(nulls.market.epic, "ON.D.SHAREB.WEEKLY.YL1.CASH.IP");
    assert_eq!(nulls.market.bid, None);
    assert_market_defaults!(&nulls.market);

    // Every strict field absent: same defaults.
    let absent = &resp.positions[2];
    assert_eq!(absent.position.deal_id, "DIAAAAABSENT1");
    assert_market_defaults!(&absent.market);

    // Integral floats for integer fields.
    let floats = &resp.positions[3];
    assert_eq!(floats.market.delay_time, 1);
    assert_eq!(floats.market.scaling_factor, 100);
    assert_eq!(floats.market.market_status, MarketState::Tradeable);

    // Unknown market status: OFFLINE, rest of the block intact.
    let unknown = &resp.positions[4];
    assert_eq!(unknown.market.market_status, MarketState::Offline);
    assert_eq!(unknown.market.lot_size, 1.0);
    assert_eq!(unknown.market.update_time_utc, "14:30:00");
}

#[test]
fn test_positions_response_market_null_fields_round_trip_is_stable() {
    let json = include_str!("../../fixtures/positions_market_null_fields.json");
    let resp: PositionsResponse = serde_json::from_str(json).expect("deserialize failed");
    let first = json_value(&resp);
    let again: PositionsResponse =
        serde_json::from_value(first.clone()).expect("round-trip positions");
    assert_eq!(json_value(&again), first);
    assert_eq!(
        again.positions[1].market.market_status,
        MarketState::Offline
    );
    assert_eq!(again.positions[1].market.scaling_factor, 1);
    assert_eq!(again.positions[3].market.delay_time, 1);
}

#[test]
fn test_position_market_unknown_instrument_type_decodes_as_unknown() {
    let json = r#"{
        "instrumentName": null,
        "expiry": null,
        "epic": "ON.D.SHAREB.WEEKLY.YL1.CASH.IP",
        "instrumentType": "SOME_NEW_TYPE",
        "delayTime": "2",
        "scalingFactor": 1.5,
        "lotSize": "10",
        "streamingPricesAvailable": "true"
    }"#;
    let pm: PositionMarket = serde_json::from_str(json).expect("deserialize failed");
    assert_eq!(pm.instrument_name, "");
    assert_eq!(pm.expiry, "");
    assert_eq!(pm.instrument_type, InstrumentType::Unknown);
    assert_eq!(pm.delay_time, 2);
    // Non-integral value for an integer field: documented default.
    assert_eq!(pm.scaling_factor, 1);
    assert_eq!(pm.lot_size, 10.0);
    assert!(pm.streaming_prices_available);
    assert_eq!(pm.market_status, MarketState::Offline);
    assert_eq!(pm.high, None);
}

#[test]
fn test_position_details_null_text_and_flag_fields_decode_as_defaults() {
    let json = r#"{
        "contractSize": null,
        "createdDate": null,
        "createdDateUTC": null,
        "dealId": "DIAAAANULLS02",
        "dealReference": null,
        "direction": "BUY",
        "limitLevel": null,
        "level": 1.5,
        "size": 4.0,
        "stopLevel": null,
        "trailingStep": null,
        "trailingStopDistance": null,
        "currency": null,
        "controlledRisk": null,
        "limitedRiskPremium": null
    }"#;
    let pd: PositionDetails = serde_json::from_str(json).expect("deserialize failed");
    assert_eq!(pd.deal_id, "DIAAAANULLS02");
    assert_eq!(pd.created_date, "");
    assert_eq!(pd.deal_reference, "");
    assert_eq!(pd.currency, "");
    assert!(!pd.controlled_risk);
    assert_eq!(pd.size, 4.0);

    // Identity and economics stay strict: a missing size still fails.
    let missing_size = json.replace("\"size\": 4.0,", "");
    assert!(serde_json::from_str::<PositionDetails>(&missing_size).is_err());
}

#[test]
fn test_working_orders_response_market_null_absent_and_odd_fields_decodes_whole_response() {
    let json = include_str!("../../fixtures/working_orders_market_null_fields.json");
    let resp: WorkingOrdersResponse = serde_json::from_str(json).expect("deserialize failed");
    assert_eq!(resp.working_orders.len(), 5);

    let ok = &resp.working_orders[0];
    assert_eq!(ok.working_order_data.deal_id, "DIBBBBHEALTHY1");
    assert_eq!(ok.market_data.exchange_id, "UK_SHARES");
    assert_eq!(ok.market_data.market_status, MarketState::Tradeable);
    assert_eq!(ok.market_data.lot_size, 1.0);

    for idx in [1, 2] {
        let wo = &resp.working_orders[idx];
        assert_eq!(wo.working_order_data.order_size, 1.0);
        assert_eq!(wo.working_order_data.order_level, 2.5);
        let m = &wo.market_data;
        assert_eq!(m.exchange_id, "");
        assert_market_defaults!(m);
    }
    assert_eq!(
        resp.working_orders[1].working_order_data.deal_id,
        "DIBBBBNULLS01"
    );
    assert_eq!(
        resp.working_orders[2].working_order_data.deal_id,
        "DIBBBBABSENT1"
    );

    let floats = &resp.working_orders[3].market_data;
    assert_eq!(floats.delay_time, 1);
    assert_eq!(floats.scaling_factor, 100);

    let unknown = &resp.working_orders[4].market_data;
    assert_eq!(unknown.market_status, MarketState::Offline);
    assert_eq!(unknown.bid, Some(2.4));

    // Round trip keeps the decoded values.
    let first = json_value(&resp);
    let again: WorkingOrdersResponse =
        serde_json::from_value(first.clone()).expect("round-trip working orders");
    assert_eq!(json_value(&again), first);
}

#[test]
fn test_working_order_data_null_text_and_flag_fields_decode_as_defaults() {
    let json = r#"{
        "dealId": "DIBBBBNULLS02",
        "direction": "SELL",
        "epic": "ON.D.SHAREB.WEEKLY.YL1.CASH.IP",
        "orderSize": 1.0,
        "orderLevel": 2.5,
        "timeInForce": "GOOD_TILL_CANCELLED",
        "goodTillDate": null,
        "goodTillDateISO": null,
        "createdDate": null,
        "createdDateUTC": null,
        "guaranteedStop": null,
        "orderType": "LIMIT",
        "stopDistance": null,
        "limitDistance": null,
        "currencyCode": null,
        "dma": null,
        "limitedRiskPremium": null
    }"#;
    let wo: WorkingOrderData = serde_json::from_str(json).expect("deserialize failed");
    assert_eq!(wo.deal_id, "DIBBBBNULLS02");
    assert_eq!(wo.created_date, "");
    assert_eq!(wo.created_date_utc, "");
    assert!(!wo.guaranteed_stop);
    assert_eq!(wo.currency_code, "");
    assert!(!wo.dma);
    assert_eq!(wo.deal_reference, None);
}
