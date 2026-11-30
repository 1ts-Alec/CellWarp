//! Zero-dependency telemetry primitives for CellWarp Phase 6 characterization.
//!
//! Provides:
//! * [`monotonic_us`] — `CLOCK_MONOTONIC` timestamps in microseconds shared
//!   across host and client processes on the same machine.
//! * [`LatencyHistogram`] — mergeable log-linear histogram (`p50/p90/p95/p99/p999/max`).
//! * [`TraceWriter`] — bounded non-blocking ring-buffered CSV trace writer.
//! * [`BenchmarkReport`], [`Baseline`], and [`compare`] — JSON summary and regression checks.

pub mod clock;
pub mod histogram;
pub mod report;
pub mod trace;

pub use clock::monotonic_us;
pub use histogram::{HistogramSummary, LatencyHistogram};
pub use report::{
    compare, Baseline, BenchmarkReport, ComparisonEntry, ComparisonResult, ShapingVerification,
};
pub use trace::{
    read_trace_meta, write_trace_meta, ClientFrameTrace, CsvRecord, HostFrameTrace, TraceWriter,
    TraceWriterStats,
};
