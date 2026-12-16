//! OpenTelemetry metrics for the exchange transports.

use std::{sync::OnceLock, time::Duration};

use opentelemetry::{global, metrics::Counter};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};

use crate::transport::error::{TransportError, TransportResult};

/// Monotonic counter of WebSocket broadcast frames dropped because a
/// subscriber fell behind the connection's ring buffer.
static LAGGED_FRAMES: OnceLock<Counter<u64>> = OnceLock::new();

fn lagged_frames_counter() -> &'static Counter<u64> {
    LAGGED_FRAMES.get_or_init(|| {
        global::meter("hpx_transport")
            .u64_counter("transport.ws.lagged_frames")
            .with_description(
                "Total WebSocket broadcast frames dropped because a subscriber fell behind",
            )
            .with_unit("{frames}")
            .build()
    })
}

/// Record dropped WebSocket broadcast frames. Only invoked on the (rare)
/// lagged path, so the instrument lookup cost is irrelevant to the hot path.
pub fn record_lagged_frames(skipped: u64) {
    lagged_frames_counter().add(skipped, &[]);
}

/// Monotonic counter of WebSocket driver-side frames dropped under
/// backpressure or as undecodable: event-channel overflow, oversized frames,
/// and invalid UTF-8 payloads. Incremented alongside the shared
/// `lagged_frames` counter so one nonzero signal drives resync.
static DROPPED_EVENTS: OnceLock<Counter<u64>> = OnceLock::new();

fn dropped_events_counter() -> &'static Counter<u64> {
    DROPPED_EVENTS.get_or_init(|| {
        global::meter("hpx_transport")
            .u64_counter("transport.ws.dropped_events")
            .with_description("Total WebSocket frames dropped under backpressure or as undecodable")
            .with_unit("{frames}")
            .build()
    })
}

/// Record driver-side dropped WebSocket frames. Only invoked on the (rare)
/// drop path, so the instrument lookup cost is irrelevant to the hot path.
pub fn record_dropped_events(skipped: u64) {
    dropped_events_counter().add(skipped, &[]);
}

/// Global meter provider installed by the first successful call.
static METER_PROVIDER: OnceLock<SdkMeterProvider> = OnceLock::new();

/// Install the global OTLP metrics pipeline.
///
/// Idempotent: a second call returns the provider installed by the first.
///
/// # Errors
///
/// Returns [`TransportError::Config`] when the OTLP exporter cannot be built.
pub fn init_metrics(endpoint: &str) -> TransportResult<SdkMeterProvider> {
    // Idempotent: installing a second global provider would orphan the first
    // pipeline (leaked exporter + reader) and split instruments across
    // providers. Return the existing instance instead.
    if let Some(existing) = METER_PROVIDER.get() {
        tracing::warn!("init_metrics called more than once; returning the existing provider");
        return Ok(existing.clone());
    }
    // Create the OTLP metrics exporter
    let exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint)
        .build()
        .map_err(|e| {
            TransportError::config(format!("Failed to create OTLP metrics exporter: {e}"))
        })?;

    // Create a periodic reader with 15-second interval
    let reader = PeriodicReader::builder(exporter)
        .with_interval(Duration::from_secs(15))
        .build();

    // Build the meter provider
    let provider = SdkMeterProvider::builder().with_reader(reader).build();

    // Set as global meter provider
    global::set_meter_provider(provider.clone());

    // A concurrent first call may win the race; prefer the stored instance so
    // every caller observes the same global provider.
    if METER_PROVIDER.set(provider.clone()).is_err()
        && let Some(existing) = METER_PROVIDER.get()
    {
        tracing::warn!("init_metrics raced; returning the existing provider");
        return Ok(existing.clone());
    }

    Ok(provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both record paths sit behind a `OnceLock` counter and must tolerate
    /// whatever the global meter currently is: with no provider installed it is
    /// a no-op proxy, and once `init_metrics_is_idempotent` has run it is the
    /// real pipeline. Either way the hot-path call sites must not panic, so
    /// this test deliberately makes no assumption about execution order.
    #[test]
    fn record_paths_are_safe_with_any_global_meter() {
        record_lagged_frames(7);
        record_dropped_events(3);
    }

    /// Installing the OTLP pipeline twice must reuse the first provider rather
    /// than orphaning its exporter/reader. The tonic exporter binds a hyper
    /// executor at build time, so this needs a runtime; building it does not
    /// connect, so no collector is required.
    #[tokio::test]
    async fn init_metrics_is_idempotent() {
        let first =
            init_metrics("http://127.0.0.1:4317").expect("exporter builds without connecting");
        let second = init_metrics("http://127.0.0.1:4317")
            .expect("a second call returns the existing provider");
        let _ = (first, second);
    }
}
