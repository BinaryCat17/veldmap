//! Grouped public-API integration tests for `veldmap-net` (mock HTTP
//! streaming pipeline, HTTP Range COG `ByteSource`, STAC API client, host
//! concurrency limits, disk cache integration, error handling, and
//! cancellation).

#![expect(
    clippy::expect_used,
    reason = "INVARIANT: integration test harness helpers panic on setup failure"
)]

mod catalog;
mod common;
mod fetcher;
mod geocode;
mod offline;
mod range;
mod stac;
