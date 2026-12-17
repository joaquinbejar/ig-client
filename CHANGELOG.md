# Changelog

## [0.23.0] - Unreleased

### Added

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
