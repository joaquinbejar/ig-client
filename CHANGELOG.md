# Changelog

## [Unreleased]

## [0.24.4] - 2026-12-31

### Fixed

- The body of a 401 or a 403 is waited for ten seconds at most. The wait had no limit, so
  an answer whose body never ended held the request forever (#181).
- What arrived of that body before the limit or a failed read is kept and decides the
  error. It was dropped, so an allowance or an expired token could look like an ordinary
  refusal, with nothing in `last_forbidden_body` and `last_refused_body` (#181).

### Changed

- The body of a 401 or a 403 is read as UTF-8, as that of any other 4xx, whatever charset
  its header names (#181).

## [0.24.3] - 2026-12-31

### Added

- `last_refused_body` on `Client` and `HttpClient`: the status and the first 2048
  characters of the body of the last 4xx returned as `AppError::Unexpected`, a 400 as well
  as a 403. `last_forbidden_body` does not change (#179).

### Fixed

- The log of a permanent 4xx says its `errorCode`, as the log of a 403 does. The body is
  waited for two seconds at most and never logged. The error does not change (#179).

## [0.24.2] - 2026-12-31

### Added

- `last_forbidden_body` on `Client` and `HttpClient`: the first 2048 characters of the
  body of the last 403 returned as `AppError::Unexpected`. A 403 without an `errorCode`
  gives its reason nowhere else. The error does not change and the body is never logged.

## [0.24.1] - 2026-12-30

### Added

- `last_unauthorized_code` on `Client`, `HttpClient` and `Auth`: IG's `errorCode` in the
  last 401 returned as `AppError::Unauthorized`. It tells wrong credentials from a session
  token that is no longer valid. The error itself does not change (#175).

### Fixed

- The log of a 401 says its `errorCode`, as the log of a 403 does. The body is never
  logged (#175).

## [0.24.0] - 2026-12-30

### Added

- `Instrument::streaming_prices_available`: whether IG streams prices for the
  instrument, as the market details say it; `None` when IG omits it.

### Changed (breaking)

- `DealingFlag`, `CategoryMarketStatus` and `StepUnit` keep a label they do not
  list in `Unknown(String)`. They serialize back to IG's text, are
  `#[non_exhaustive]` and are no longer `Copy`.

### Fixed

- A price update with a dealing flag that is not listed is read. The whole
  update, prices included, was refused, so the instrument stayed without a quote.
- A category row or the details of a market with an `instrumentType` that is not
  listed are read, with `InstrumentType::Unknown`, as positions and working
  orders already were.

## [0.23.1] - 2026-12-30

### Fixed

- `StreamerClient` drops the task of a finished subscription when the next one is
  made. It kept every one until `disconnect`, so a session that subscribes again
  and again grew for its whole life.

## [0.23.0] - 2026-12-30

### Added

- `StreamerClient::price_events` subscribes like `price_subscribe` and yields
  `PriceEvent`: the updates, an update that does not parse with its field and
  value, and the end of the subscription with IG's code and message when IG
  refused it. `price_subscribe` hides all three behind an empty update or a
  closed receiver; its behaviour does not change.

### Changed (breaking)

- `ActivityType` and `ActionType` keep a label they do not list in
  `Unknown(String)` instead of failing the page of activity that carries it.
  They serialize back to IG's text, are `#[non_exhaustive]` and are no longer
  `Copy`. `ActionType::Unknown` had no text before.
- `Activity::status` is an `Option<ActivityStatus>` (`Accepted`, `Rejected`,
  `Unknown(String)`) instead of an `Option<Status>`. `Status` keeps refusing
  unknown labels: order confirmations and trade updates are read with it.

### Fixed

- `ActionType::LimitOrderAmended` and the activity status `UNKNOWN`, both in
  IG's reference for `GET /history/activity`, are read. Either one made the
  whole page of up to 500 activities undecodable.
- `actions: null` in the details of an activity is an empty list.
- Dropping the receiver of a `StreamerClient` subscription unsubscribes at once.
  It used to wait for the next update, so a quiet instrument kept its place in
  IG's limit of streamed instruments.

## [0.22.1] - 2026-12-17

### Fixed

- Reject duplicate or conflicting signs on either side of currency prefixes in
  `parse_transaction_amount` (e.g. `E--0.50`, `+£-12.50`) so malformed amounts
  return `AppError::InvalidInput` instead of double-negating into a positive
  value (#160).
- Extend `initialize_ig_options_table` backfill to also repair rows carrying
  unnormalized IG currency symbols (`E`, `e`, `€`, `£`, `$`, `US$`, `A$`,
  `C$`, `S$`) while preserving malformed rows untouched and logging them for
  manual review (#160).
  - **Recovery notes for previously migrated rows**: Calling
    `initialize_ig_options_table` automatically repairs valid rows left with
    raw currency symbols (e.g. `currency = 'E'`, `pnl_eur IS NULL`,
    `is_fee = false`). To identify any rows that may have been affected by
    duplicate signs in `profitAndLoss` before this fix, inspect `ig_options`
    with:
    ```sql
    SELECT id, reference, amount, currency, pnl_eur, is_fee, raw
    FROM ig_options
    WHERE raw ~ '"profitAndLoss"\s*:\s*"[^"]*[+-][^"]*[+-]';
    ```
    Preserve any matching rows, verify the true amount against the broker
    statement, and validate the corrected replacement before updating the stored
    row (do not delete and blindly re-import the same malformed broker payload,
    as the updated parser now rejects duplicate signs).

## [0.22.0] - 2026-12-17

### Removed (breaking)

- Removed retired `MARKET:{epic}` streaming APIs (`StreamerClient::market_subscribe`,
  `StreamingMarketField`, `PresentationMarketData`, `MarketFields`,
  `market_data_from_item_update`) because IG retired the `MARKET:` Lightstreamer
  group (#145, #149).
- Removed dead `MARKET:`-only fields from `PriceFields` (`bid`, `offer`,
  `change`, `change_pct`, `market_delay`, `market_state`, `update_time`) so
  callers migrating from `MARKET:` to `PRICE:` get a compile-time error instead
  of silent `None` values (#149).
- Changed `DynamicMarketStreamer::new` parameter type from
  `HashSet<StreamingMarketField>` to `HashSet<StreamingPriceField>` (#146).
  - **Migration note (#148)**: Replace `StreamerClient::market_subscribe` with
    `StreamerClient::price_subscribe` (or `QuoteStreamer` / `DynamicMarketStreamer`
    with `StreamingPriceField`), and read `PriceFields::bid_price1`,
    `ask_price1`, `net_chg`, `net_chg_pct`, `delay`, `dealing_flag`, and
    `timestamp` instead of the removed `MARKET:` fields.

### Added

- Support IG UK two-level `OPTIONS` categories via `CategoryInstrumentsQuery`
  (`referenceEpic` / `maturityType` filtering) and `totalPages`-aware pagination
  while remaining backwards compatible with IG EU (#144).
- `AppError::HistoryPagination` for 1-based paginated history endpoints
  (`history/transactions` and `indicativecostsandcharges/history`) when page
  metadata is invalid, inconsistent (shrinking or zeroed mid-traversal), or
  reaches the safety page limit (#138).

### Changed

- `build_market_hierarchy` now propagates navigation errors (including `404`
  mapped to `AppError::NotFound`, rate limits, and generic API failures)
  instead of silently returning partial trees (#131).
- All interpolated REST path segments and query parameters in `Client` are now
  RFC-3986 percent-encoded, and `.` / `..` path segments are rejected with
  `AppError::InvalidInput` before dispatch (#139).
- Set minimum supported Rust version (MSRV) to `1.99` and upgrade
  `lightstreamer-rs` to `1.1` along with workspace dependencies to their latest
  stable releases.
- Migrated `DynamicMarketStreamer` (with new `DynamicMarketStreamer::with_client`
  constructor and automatic shutdown signalling when a `PRICE:` subscription is
  refused) and all streaming examples to `PRICE:{accountId}:{epic}` without
  logging account-scoped item names (#146, #147).

### Changed (breaking)

- `MarketService` adds a new required method `get_category_instruments_filtered`
  accepting `CategoryInstrumentsQuery`, and `MarketData`, `CategoryInstrument`,
  and `CategoryInstrumentsMetadata` add new public fields for IG UK two-level
  categories and pagination (#144). Custom `MarketService` implementations (e.g.
  mocks) and exhaustive struct literals must be updated.
- `AppError` (which is not `#[non_exhaustive]`) adds the
  `AppError::HistoryPagination` variant (#138); exhaustive `match` arms without
  a wildcard must handle it.
- `StoreTransaction` now implements `TryFrom<AccountTransaction>` (instead of
  infallible `From<AccountTransaction>`), returning `AppError::InvalidInput` on
  unparseable amounts or dates (#132).
- `StoreTransaction` adds native `amount: f64` and `currency: String` fields
  (normalizing IG symbols `E`/`€` → `EUR`, `£` → `GBP`, `$` → `USD`) and changes
  `pnl_eur` from `f64` to `Option<f64>` (`Some(amount)` only for EUR
  transactions, `None` for non-EUR currencies such as GBP) (#132).
  - **Upgrade notes**: Replace `StoreTransaction::from(tx)` with
    `StoreTransaction::try_from(tx)?`, read `tx.amount` / `tx.currency` for
    native amounts, and handle `tx.pnl_eur` as `Option<f64>`. Note that
    `TransactionList::try_from_vec` stops on the first invalid row (for example
    an empty or `"-"` `profitAndLoss`); callers that want partial ingestion
    should convert row by row with `StoreTransaction::try_from` and log any
    failing rows. Existing `ig_options` tables are migrated automatically by
    `initialize_ig_options_table` (`pnl_eur` made nullable, `amount` and
    `currency` columns added, and legacy rows backfilled from `raw` with
    `pnl_eur` cleared for non-EUR currencies; if any rows had non-JSON `raw`
    payloads or corrupted legacy values, delete and re-import them).

### Fixed

- Serialize per-key login, proactive refresh, and reactive 401 forced refresh
  (single-flight with session-generation recheck), complete v2 account selection
  before publishing the session, preserve switched accounts across
  re-authentication, and require a nonempty replacement `X-SECURITY-TOKEN` from
  `PUT /session` (#127).
- Align OAuth (v3) `ws_info()` streaming token requests and returned
  `WebsocketInfo.account_id` with the client's currently selected account before
  and after session refreshes (#128).
- Revoke every warmed API key slot in `HttpClient::logout()` without logging
  into cold slots, always clearing local sessions even when a revocation fails
  (#140).
- Key `market_hierarchy_nodes` by `(exchange, id)` and `market_instruments` by
  `(exchange, epic)` with idempotent legacy migration (including repair of
  cross-exchange node references) so IG EU and IG UK catalogs coexist cleanly
  in one PostgreSQL database (#129).
- Prefer explicit UTC market timestamps (`updateTimeUTC`) and reject ambiguous
  local `updateTime` values when persisting market instruments instead of
  interpreting them in the local machine timezone (#130).
- Batch `HistoricalPricesDatabaseService::store_prices` using PostgreSQL
  `UNNEST` in chunks of 500 with intra-batch deduplication (#141).
- Preserve previous quote age on malformed PRICE updates and invalidate cached
  quotes in `QuoteStreamer` on continuity-loss events (`Activated`,
  `SnapshotCleared`, `Deferred`, `Undecodable`, `Rejected`, `Unsubscribed`)
  (#133).
- Make `QuoteStreamer::close()` idempotent and safe against tasks subscribed
  concurrently with shutdown (#134).
- Add bounded recovery in `QuoteStreamer` for unactivated subscriptions after
  `SessionEvent::RequestOutcomeUncertain`, retiring the old subscription before
  replacement while preserving healthy subscriptions activated by a delayed
  `SUBOK` (#157).
- Make `DynamicMarketStreamer::start()` idempotent, release `lifecycle_lock`
  during network setup with cancellable startup and EPIC reconciliation,
  invalidate generation on teardown, and surface typed shutdown errors when
  teardown fails or times out (#135).

## [0.21.3] - 2026-12-04

### Fixed

- One position whose `market` block had a null, missing or unexpected field
  made `get_positions()` fail for the whole account (#125). The same applied to
  the `marketData` block of `get_working_orders()`.

On an IG UK demo spread bet account, a single open share weekly option position
(`ON.D.<share>...YL1.CASH.IP`, `OPT_SHARES`) made every positions read fail
until that position was closed. The raw IG body was not captured, so the exact
field that broke decoding is not known; the fix covers every formerly strict
field of the block. Public field types are unchanged; null or absent values
decode to a documented default:

| Field (`PositionMarket` and `AccountMarketData`) | Null or absent decodes to |
|---|---|
| `lotSize`, `percentageChange`, `netChange` | `0.0` |
| `updateTime`, `updateTimeUTC`, `instrumentName`, `expiry` | `""` |
| `delayTime` | `0` |
| `scalingFactor` | `1` |
| `streamingPricesAvailable` | `false` |
| `marketStatus` | `MarketState::Offline` |
| `instrumentType` | `InstrumentType::Unknown` |
| `exchangeId` (`AccountMarketData` only) | `""` |

- `delayTime` and `scalingFactor` also accept an integral float (`1.0`) or an
  integer string; a non-integral value decodes to the default above.
- Numeric fields accept a numeric string; any other unexpected value decodes to
  the default and logs a warning.
- An unknown `marketStatus` decodes as `MarketState::Offline` (never as
  tradeable) and an unknown `instrumentType` as `InstrumentType::Unknown`,
  both with a warning.
- `PositionDetails`: `createdDate`, `dealReference` and `currency` decode null
  or absent as `""`, `controlledRisk` as `false`.
- `WorkingOrderData`: `createdDate`, `createdDateUTC` and `currencyCode` decode
  null or absent as `""`, `guaranteedStop` and `dma` as `false`.

Deal id, direction, level and size (and the order equivalents) stay strict.

## [0.20.0] - 2026-11-25

### Changed (breaking)

- `PositionDetails::contract_size` is now `Option<f64>`.
- `PositionDetails::created_date_utc` is now `Option<String>`.
- `ExpiryDetails::last_dealing_date` is now `Option<String>`.

A missing or null `contractSize`, `createdDateUTC` or `lastDealingDate` failed
deserialization of the whole positions or market details response. They now
decode as `None`. Adding two positions keeps `contract_size` only when both
sides report it.

## [0.19.0] - 2026-11-25

### Changed (breaking)

- `CategoryInstrument::instrument_type` is now `Option<InstrumentType>`.
- `CategoryInstrument::otc_tradeable` is now `Option<bool>`.
- `CategoryInstrument::market_status` is now `Option<CategoryMarketStatus>`.

IG UK demo `GET /categories/{id}/instruments` rows (for example `OPTIONS`) omit
these fields, so decoding the whole page failed. Converting into `MarketData`
maps a missing type to `InstrumentType::Unknown` and a missing status to
`"UNKNOWN"`.

### Added

- `CategoryInstrument::reference_epic` (`referenceEpic`).
- `CategoryInstrument::maturity_type` (`maturityType`, e.g. `DAILY`, `WEEKLY`).
