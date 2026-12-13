use super::{ExpectedMissClassifier, Instant, RestLatency, classify_expected_miss};

/// Emit the structured `REST_LATENCY` tracing line for one transport round-trip.
///
/// 2xx responses log at `debug` (normal flow — no spam), non-2xx at `warn`
/// (order rejections / throttling — the exact case we are diagnosing).
///
/// Expected misses log at `debug`: by default only GET 404 (reconciliation
/// lookups of already-terminal orders), or whatever the injected
/// `ExpectedMissClassifier` accepts. All 5xx responses and auth/rate-limit
/// failures (401/403/429) still log at `warn`.
///
/// No allocation beyond the tracing macros' zero-cost structured fields.
#[expect(
    clippy::too_many_arguments,
    reason = "one structured latency line needs all five lifecycle probes"
)]
pub(crate) fn emit_rest_latency(
    method: &http::Method,
    path: &str,
    status: http::StatusCode,
    t1: Instant,
    t1_start: Instant,
    t2: Instant,
    t3: Instant,
    t_done: Instant,
    details: Option<RestLatency>,
    expected_miss_classifier: Option<&ExpectedMissClassifier>,
) {
    let prep_us = t1.duration_since(t1_start).as_micros() as u64;
    let ttfb_ms = t3.duration_since(t2).as_millis() as u64;
    let (body_us, parse_us, total_ms) = match details {
        Some(d) => (d.body_us, d.parse_us, d.total_ms),
        None => (
            t_done.duration_since(t3).as_micros() as u64,
            0,
            t_done.duration_since(t1_start).as_millis() as u64,
        ),
    };
    // Expected misses (conservative GET-404 default, or the venue-injected
    // classifier) log at debug, not warn.
    let expected_miss = classify_expected_miss(expected_miss_classifier, method, path, status);
    // A 4xx that is not an access/rate-limit failure is a business rejection:
    // the request reached the venue, was authenticated and answered, and the
    // venue declined it (insufficient margin, unknown order, price out of
    // range). The calling layer already logs the semantic reason, so warning
    // here too only duplicates it and buries genuine operational problems —
    // observed: 30 WARNs in 90 minutes for 10ms round-trips that were simply
    // declined orders. Server errors and auth/throttle failures are the
    // operational anomalies this line exists to surface.
    let operational_failure =
        status.is_server_error() || matches!(status.as_u16(), 401 | 403 | 429);
    if status.is_success() || expected_miss || !operational_failure {
        tracing::debug!(
            target: "rest_latency",
            method = %method,
            path = %path,
            status = status.as_u16(),
            prep_us,
            ttfb_ms,
            body_us,
            parse_us,
            total_ms,
            "REST_LATENCY | Total: {total_ms}ms | Prep(Serialize+Sign): {prep_us}us | Net_TTFB: {ttfb_ms}ms | Body: {body_us}us | Parse: {parse_us}us | Code: {status}"
        );
    } else {
        tracing::warn!(
            target: "rest_latency",
            method = %method,
            path = %path,
            status = status.as_u16(),
            prep_us,
            ttfb_ms,
            body_us,
            parse_us,
            total_ms,
            "REST_LATENCY | Total: {total_ms}ms | Prep(Serialize+Sign): {prep_us}us | Net_TTFB: {ttfb_ms}ms | Body: {body_us}us | Parse: {parse_us}us | Code: {status}"
        );
    }
}
