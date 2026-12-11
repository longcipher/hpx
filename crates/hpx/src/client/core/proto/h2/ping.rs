//! HTTP2 Ping usage
//!
//! core uses HTTP2 pings for two purposes:
//!
//! 1. Adaptive flow control using BDP
//! 2. Connection keep-alive
//!
//! Both cases are optional.
//!
//! # BDP Algorithm
//!
//! 1. When receiving a DATA frame, if a BDP ping isn't outstanding: 1a. Record current time. 1b.
//!    Send a BDP ping.
//! 2. Increment the number of received bytes.
//! 3. When the BDP ping ack is received: 3a. Record duration from sent time. 3b. Merge RTT with a
//!    running average. 3c. Calculate bdp as bytes/rtt. 3d. If bdp is over 2/3 max, set new max to
//!    bdp and update windows.

use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{self, Poll},
    time::{Duration, Instant},
};

use http2::{Ping, PingPong};
use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::client::core::{
    self, Error,
    rt::{Sleep, Time},
};

type WindowSize = u32;

pub(super) const fn disabled() -> Recorder {
    Recorder { shared: None }
}

pub(super) fn channel(ping_pong: PingPong, config: Config, timer: Time) -> (Recorder, Ponger) {
    debug_assert!(
        config.is_enabled(),
        "ping channel requires bdp or keep-alive config",
    );

    let bdp = config.bdp_initial_window.map(|wnd| Bdp {
        current: wnd,
        max_bandwidth: 0.0,
        rtt: 0.0,
        ping_delay: Duration::from_millis(100),
        stable_count: 0,
    });

    let now = timer.now();
    let bdp_enabled = bdp.is_some();
    let keep_alive_enabled = config.keep_alive_interval.is_some();
    let next_bdp_at = bdp_enabled.then_some(now);

    let keep_alive = config.keep_alive_interval.map(|interval| KeepAlive {
        interval,
        timeout: config.keep_alive_timeout,
        while_idle: config.keep_alive_while_idle,
        sleep: timer.sleep(interval),
        state: KeepAliveState::Init,
        timer: timer.clone(),
    });

    let shared = Arc::new(Shared {
        bytes: AtomicU64::new(0),
        last_read_at: AtomicU64::new(0),
        is_keep_alive_timed_out: AtomicBool::new(false),
        conn_closed: AtomicBool::new(false),
        closed_notify: Arc::new(Notify::new()),
        bdp_enabled,
        keep_alive_enabled,
        start: now,
        timer,
        inner: Mutex::new(PingInner {
            ping_pong,
            ping_sent_at: None,
            next_bdp_at,
        }),
    });

    (
        Recorder {
            shared: Some(shared.clone()),
        },
        Ponger {
            bdp,
            keep_alive,
            shared,
        },
    )
}

#[derive(Debug, Clone)]
pub(crate) struct Config {
    bdp_initial_window: Option<WindowSize>,
    /// If no frames are received in this amount of time, a PING frame is sent.
    keep_alive_interval: Option<Duration>,
    /// After sending a keepalive PING, the connection will be closed if
    /// a pong is not received in this amount of time.
    keep_alive_timeout: Duration,
    /// If true, sends pings even when there are no active streams.
    keep_alive_while_idle: bool,
}

#[derive(Clone)]
pub(crate) struct Recorder {
    shared: Option<Arc<Shared>>,
}

pub(super) struct Ponger {
    bdp: Option<Bdp>,
    keep_alive: Option<KeepAlive>,
    shared: Arc<Shared>,
}

struct Shared {
    bytes: AtomicU64,
    last_read_at: AtomicU64,
    is_keep_alive_timed_out: AtomicBool,
    /// Set once when the underlying h2 connection has ended (keep-alive
    /// timeout, GOAWAY, I/O error, ...). Guards `closed_notify` and lets
    /// in-flight request futures fail fast instead of parking until the
    /// caller's request timeout.
    conn_closed: AtomicBool,
    /// Wakes tasks waiting on in-flight requests when the connection ends.
    closed_notify: Arc<Notify>,
    bdp_enabled: bool,
    keep_alive_enabled: bool,
    start: Instant,
    timer: Time,
    inner: Mutex<PingInner>,
}

struct PingInner {
    ping_pong: PingPong,
    ping_sent_at: Option<Instant>,
    next_bdp_at: Option<Instant>,
}

struct Bdp {
    /// Current BDP in bytes
    current: u32,
    /// Largest bandwidth we've seen so far.
    max_bandwidth: f64,
    /// Round trip time in seconds
    rtt: f64,
    /// Delay the next ping by this amount.
    ///
    /// This will change depending on how stable the current bandwidth is.
    ping_delay: Duration,
    /// The count of ping round trips where BDP has stayed the same.
    stable_count: u32,
}

struct KeepAlive {
    /// If no frames are received in this amount of time, a PING frame is sent.
    interval: Duration,
    /// After sending a keepalive PING, the connection will be closed if
    /// a pong is not received in this amount of time.
    timeout: Duration,
    /// If true, sends pings even when there are no active streams.
    while_idle: bool,
    state: KeepAliveState,
    sleep: Pin<Box<dyn Sleep>>,
    timer: Time,
}

enum KeepAliveState {
    Init,
    Scheduled(Instant),
    PingSent,
}

pub(super) enum Ponged {
    SizeUpdate(WindowSize),
    KeepAliveTimedOut,
}

#[derive(Debug)]
pub(super) struct KeepAliveTimedOut;

// ===== impl Config =====

impl Config {
    /// Creates a new `Config` with the specified parameters.
    pub(crate) const fn new(
        adaptive_window: bool,
        initial_window_size: u32,
        keep_alive_interval: Option<Duration>,
        keep_alive_timeout: Duration,
        keep_alive_while_idle: bool,
    ) -> Self {
        Self {
            bdp_initial_window: if adaptive_window {
                Some(initial_window_size)
            } else {
                None
            },
            keep_alive_interval,
            keep_alive_timeout,
            keep_alive_while_idle,
        }
    }

    pub(super) const fn is_enabled(&self) -> bool {
        self.bdp_initial_window.is_some() || self.keep_alive_interval.is_some()
    }
}

// ===== impl Recorder =====

impl Recorder {
    pub(crate) fn record_data(&self, len: usize) {
        let shared = if let Some(ref shared) = self.shared {
            shared
        } else {
            return;
        };

        let now = shared.timer.now();
        shared.update_last_read_at(now);

        // are we ready to send another bdp ping?
        // if not, we don't need to record bytes either

        if !shared.bdp_enabled {
            return;
        }

        let mut inner = shared.inner.lock();
        if let Some(next_bdp_at) = inner.next_bdp_at {
            if now < next_bdp_at {
                return;
            }
            inner.next_bdp_at = None;
        }

        shared.bytes.fetch_add(len as u64, Ordering::Relaxed);

        if !inner.is_ping_sent() {
            inner.send_ping(&shared.timer);
        }
    }

    pub(crate) fn record_non_data(&self) {
        let shared = if let Some(ref shared) = self.shared {
            shared
        } else {
            return;
        };

        let now = shared.timer.now();
        shared.update_last_read_at(now);
    }

    /// If the incoming stream is already closed, convert self into
    /// a disabled reporter.
    pub(super) fn for_stream(self, stream: &http2::RecvStream) -> Self {
        if stream.is_end_stream() {
            disabled()
        } else {
            self
        }
    }

    pub(super) fn ensure_not_timed_out(&self) -> core::Result<()> {
        if let Some(ref shared) = self.shared
            && shared.is_keep_alive_timed_out.load(Ordering::Acquire)
        {
            return Err(KeepAliveTimedOut.crate_error());
        }

        // else
        Ok(())
    }

    /// Returns true if the underlying h2 connection has ended.
    pub(super) fn is_conn_closed(&self) -> bool {
        self.shared
            .as_ref()
            .is_some_and(|shared| shared.is_conn_closed())
    }

    /// Returns a future that resolves once the underlying h2 connection has
    /// ended. Tasks waiting on in-flight requests should poll this alongside
    /// their own future so a dead connection fails fast instead of parking
    /// until the caller's request timeout.
    pub(super) fn closed_notified(&self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        self.shared.as_ref().map(|shared| {
            let notify = shared.closed_notify.clone();
            let fut: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
                notify.notified().await;
            });
            fut
        })
    }
}

// ===== impl Ponger =====

impl Ponger {
    #[expect(
        clippy::expect_used,
        reason = "is_ping_sent() true implies ping_sent_at was set; pong implies ping was sent"
    )]
    pub(super) fn poll(&mut self, cx: &mut task::Context<'_>) -> Poll<Ponged> {
        let now = self.shared.timer.now();
        let is_idle = self.is_idle();
        let mut inner = self.shared.inner.lock();

        if let Some(ref mut ka) = self.keep_alive {
            ka.maybe_schedule(is_idle, &self.shared, &inner);
            ka.maybe_ping(cx, is_idle, &self.shared, &mut inner);
        }

        if !inner.is_ping_sent() {
            // Ensure the keep-alive timer stays armed: poll the sleep so its
            // waker is (re)registered even on rounds where `maybe_ping`
            // returned early with a pending sleep, and process an expired
            // deadline that was never polled. Without this, an idle h2
            // connection whose Conn task is only woken by this timer can
            // stop sending keep-alive PINGs; the server then silently closes
            // the idle connection and the pool later reuses a dead
            // connection, hanging requests until the TCP retransmit timeout.
            if let Some(ref mut ka) = self.keep_alive {
                ka.ensure_armed(cx, is_idle, &self.shared, &mut inner);
            }
            return Poll::Pending;
        }

        match inner.ping_pong.poll_pong(cx) {
            Poll::Ready(Ok(_pong)) => {
                let start = inner
                    .ping_sent_at
                    .take()
                    .expect("pong received implies ping_sent_at");
                let rtt = now - start;
                trace!("recv pong");

                if let Some(ref mut ka) = self.keep_alive {
                    self.shared.update_last_read_at(now);
                    ka.maybe_schedule(is_idle, &self.shared, &inner);
                    ka.maybe_ping(cx, is_idle, &self.shared, &mut inner);
                }

                if let Some(ref mut bdp) = self.bdp {
                    let bytes = self.shared.bytes.swap(0, Ordering::AcqRel) as usize;
                    trace!("received BDP ack; bytes = {}, rtt = {:?}", bytes, rtt);

                    let update = bdp.calculate(bytes, rtt);
                    inner.next_bdp_at = Some(now + bdp.ping_delay);
                    if let Some(update) = update {
                        return Poll::Ready(Ponged::SizeUpdate(update));
                    }
                }
            }
            Poll::Ready(Err(_e)) => {
                debug!("pong error: {}", _e);
            }
            Poll::Pending => {
                if let Some(ref mut ka) = self.keep_alive
                    && matches!(ka.maybe_timeout(cx), Err(KeepAliveTimedOut))
                {
                    self.keep_alive = None;
                    self.shared
                        .is_keep_alive_timed_out
                        .store(true, Ordering::Release);
                    return Poll::Ready(Ponged::KeepAliveTimedOut);
                }
            }
        }

        // The waker is registered by the keep-alive timer (`ensure_armed` /
        // `maybe_timeout`) or by `poll_pong`; returning Pending here does not
        // lose it.
        Poll::Pending
    }

    fn is_idle(&self) -> bool {
        Arc::strong_count(&self.shared) <= 2
    }

    /// Mark the connection as closed so in-flight request tasks fail fast.
    pub(super) fn mark_conn_closed(&self) {
        self.shared.mark_conn_closed();
    }
}

// ===== impl Shared =====

impl Shared {
    fn update_last_read_at(&self, now: Instant) {
        if self.keep_alive_enabled {
            let nanos = now.duration_since(self.start).as_nanos() as u64;
            self.last_read_at.store(nanos, Ordering::Release);
        }
    }

    fn last_read_at(&self) -> Instant {
        let nanos = self.last_read_at.load(Ordering::Acquire);
        self.start + Duration::from_nanos(nanos)
    }

    /// Record that the underlying h2 connection has ended and wake any task
    /// waiting on in-flight requests so they can fail fast.
    fn mark_conn_closed(&self) {
        if !self.conn_closed.swap(true, Ordering::AcqRel) {
            self.closed_notify.notify_waiters();
        }
    }

    fn is_conn_closed(&self) -> bool {
        self.conn_closed.load(Ordering::Acquire)
    }
}

impl PingInner {
    fn send_ping(&mut self, timer: &Time) {
        match self.ping_pong.send_ping(Ping::opaque()) {
            Ok(()) => {
                self.ping_sent_at = Some(timer.now());
                trace!("sent ping");
            }
            Err(_err) => {
                debug!("error sending ping: {}", _err);
            }
        }
    }

    const fn is_ping_sent(&self) -> bool {
        self.ping_sent_at.is_some()
    }
}

// ===== impl Bdp =====

/// Any higher than this likely will be hitting the TCP flow control.
const BDP_LIMIT: usize = 1024 * 1024 * 16;

impl Bdp {
    fn calculate(&mut self, bytes: usize, rtt: Duration) -> Option<WindowSize> {
        // No need to do any math if we're at the limit.
        if self.current as usize == BDP_LIMIT {
            self.stabilize_delay();
            return None;
        }

        // average the rtt
        let rtt = seconds(rtt);
        if self.rtt == 0.0 {
            // First sample means rtt is first rtt.
            self.rtt = rtt;
        } else {
            // Weigh this rtt as 1/8 for a moving average.
            self.rtt = (rtt - self.rtt).mul_add(0.125, self.rtt);
        }

        // calculate the current bandwidth
        let bw = (bytes as f64) / (self.rtt * 1.5);
        trace!("current bandwidth = {:.1}B/s", bw);

        if bw < self.max_bandwidth {
            // not a faster bandwidth, so don't update
            self.stabilize_delay();
            return None;
        }
        self.max_bandwidth = bw;

        // if the current `bytes` sample is at least 2/3 the previous
        // bdp, increase to double the current sample.
        if bytes >= self.current as usize * 2 / 3 {
            self.current = (bytes * 2).min(BDP_LIMIT) as WindowSize;
            trace!("BDP increased to {}", self.current);

            self.stable_count = 0;
            self.ping_delay /= 2;
            Some(self.current)
        } else {
            self.stabilize_delay();
            None
        }
    }

    fn stabilize_delay(&mut self) {
        if self.ping_delay < Duration::from_secs(10) {
            self.stable_count += 1;

            if self.stable_count >= 2 {
                self.ping_delay *= 4;
                self.stable_count = 0;
            }
        }
    }
}

fn seconds(dur: Duration) -> f64 {
    const NANOS_PER_SEC: f64 = 1_000_000_000.0;
    let secs = dur.as_secs() as f64;
    secs + f64::from(dur.subsec_nanos()) / NANOS_PER_SEC
}

// ===== impl KeepAlive =====

impl KeepAlive {
    fn maybe_schedule(&mut self, is_idle: bool, shared: &Shared, inner: &PingInner) {
        match self.state {
            KeepAliveState::Init => {
                if !self.while_idle && is_idle {
                    return;
                }

                self.schedule(shared);
            }
            KeepAliveState::PingSent => {
                if inner.is_ping_sent() {
                    return;
                }
                self.schedule(shared);
            }
            KeepAliveState::Scheduled(..) => (),
        }
    }

    fn schedule(&mut self, shared: &Shared) {
        let interval = shared.last_read_at() + self.interval;
        self.state = KeepAliveState::Scheduled(interval);
        self.timer.reset(&mut self.sleep, interval);
    }

    fn maybe_ping(
        &mut self,
        cx: &mut task::Context<'_>,
        is_idle: bool,
        shared: &Shared,
        inner: &mut PingInner,
    ) {
        match self.state {
            KeepAliveState::Scheduled(at) => {
                if Pin::new(&mut self.sleep).poll(cx).is_pending() {
                    return;
                }
                // check if we've received a frame while we were scheduled
                if shared.last_read_at() + self.interval > at {
                    self.state = KeepAliveState::Init;
                    cx.waker().wake_by_ref(); // schedule us again
                    return;
                }
                if !self.while_idle && is_idle {
                    trace!("keep-alive no need to ping when idle and while_idle=false");
                    return;
                }
                trace!("keep-alive interval ({:?}) reached", self.interval);
                inner.send_ping(&shared.timer);
                self.state = KeepAliveState::PingSent;
                let timeout = self.timer.now() + self.timeout;
                self.timer.reset(&mut self.sleep, timeout);
            }
            KeepAliveState::Init | KeepAliveState::PingSent => (),
        }
    }

    fn maybe_timeout(&mut self, cx: &mut task::Context<'_>) -> Result<(), KeepAliveTimedOut> {
        match self.state {
            KeepAliveState::PingSent => {
                if Pin::new(&mut self.sleep).poll(cx).is_pending() {
                    return Ok(());
                }
                trace!("keep-alive timeout ({:?}) reached", self.timeout);
                Err(KeepAliveTimedOut)
            }
            KeepAliveState::Init | KeepAliveState::Scheduled(..) => Ok(()),
        }
    }

    /// Re-arm the keep-alive timer from the caller's poll round.
    ///
    /// `Ponger::poll` returns `Poll::Pending` whenever no PING is
    /// outstanding. If the scheduled sleep was already polled in that same
    /// round its waker is registered and nothing further is needed; but if
    /// the deadline has since elapsed without being processed (e.g. the Conn
    /// task was woken by an unrelated event), fall through to `maybe_ping` so
    /// the PING is sent (or the timer re-armed) instead of stalling until the
    /// next poll.
    fn ensure_armed(
        &mut self,
        cx: &mut task::Context<'_>,
        is_idle: bool,
        shared: &Shared,
        inner: &mut PingInner,
    ) {
        if matches!(self.state, KeepAliveState::Scheduled(_))
            && Pin::new(&mut self.sleep).poll(cx).is_ready()
        {
            self.maybe_ping(cx, is_idle, shared, inner);
        }
    }
}

// ===== impl KeepAliveTimedOut =====

impl KeepAliveTimedOut {
    pub(super) fn crate_error(self) -> Error {
        Error::new(crate::client::core::error::Kind::Http2).with(self)
    }
}

impl fmt::Display for KeepAliveTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("keep-alive timed out")
    }
}

impl std::error::Error for KeepAliveTimedOut {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&crate::client::core::error::TimedOut)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use tokio::{io::duplex, runtime::Builder as RuntimeBuilder};

    use super::*;
    use crate::client::core::rt::{ArcTimer, TokioTimer};
    async fn build_ping_pong() -> PingPong {
        use std::{future::Future, task::Poll};

        let (client_io, server_io) = duplex(1024);

        // The vendored h2 fork buffers the client preface and lets the
        // connection driver write it, so the server handshake only completes
        // once the client connection is polled. Drive both until the server
        // handshake resolves, then drop the pair.
        let (_, mut client_conn) = http2::client::handshake(client_io)
            .await
            .expect("client handshake");
        let ping_pong = client_conn.ping_pong().expect("ping_pong");

        let mut server = std::pin::pin!(http2::server::handshake(server_io));
        let mut client_conn = std::pin::pin!(client_conn);
        let _server_conn = std::future::poll_fn(|cx| {
            if let Poll::Ready(res) = server.as_mut().poll(cx) {
                return Poll::Ready(res);
            }
            let _ = client_conn.as_mut().poll(cx);
            Poll::Pending
        })
        .await
        .expect("server handshake");

        ping_pong
    }

    #[test]
    fn record_data_does_not_block_when_bdp_disabled() {
        let rt = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (recorder, _ponger) = rt.block_on(async {
            let ping_pong = build_ping_pong().await;
            let config = Config::new(
                false,
                0,
                Some(Duration::from_secs(60)),
                Duration::from_secs(5),
                true,
            );
            let timer = Time::Timer(ArcTimer::new(TokioTimer::new()));
            channel(ping_pong, config, timer)
        });

        let shared = recorder.shared.as_ref().expect("shared").clone();
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let lock_handle = std::thread::spawn(move || {
            let _guard = shared.inner.lock();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });

        locked_rx.recv().expect("lock acquired");

        let recorder_clone = recorder;
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            recorder_clone.record_data(1);
            let _ = done_tx.send(());
        });

        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_ok(),
            "record_data blocked while shared lock held"
        );

        let _ = release_tx.send(());
        let _ = lock_handle.join();
    }
    #[test]
    fn bdp_calculate_grows_then_stabilizes() {
        let mut bdp = Bdp {
            current: 1024,
            max_bandwidth: 0.0,
            rtt: 0.0,
            ping_delay: Duration::from_millis(100),
            stable_count: 0,
        };
        assert_eq!(bdp.calculate(1024, Duration::from_millis(100)), Some(2048));
        assert_eq!(bdp.current, 2048);
        assert_eq!(bdp.ping_delay, Duration::from_millis(50));
        assert_eq!(bdp.stable_count, 0);

        // A sample below 2/3 of the current BDP does not grow the window.
        assert_eq!(bdp.calculate(10, Duration::from_millis(100)), None);
        assert_eq!(bdp.stable_count, 1);
        assert_eq!(bdp.calculate(10, Duration::from_millis(100)), None);
        assert_eq!(bdp.ping_delay, Duration::from_millis(200));
        assert_eq!(bdp.stable_count, 0);

        // At the hard limit the BDP is capped and the delay stabilizes.
        bdp.current = BDP_LIMIT as u32;
        assert_eq!(bdp.calculate(usize::MAX, Duration::from_millis(1)), None);
        assert_eq!(bdp.current, BDP_LIMIT as u32);
    }

    #[test]
    fn bdp_slow_sample_keeps_window() {
        let mut bdp = Bdp {
            current: 1024,
            max_bandwidth: 100_000.0,
            rtt: 0.1,
            ping_delay: Duration::from_millis(100),
            stable_count: 0,
        };
        assert_eq!(bdp.calculate(1, Duration::from_millis(100)), None);
        assert_eq!(bdp.current, 1024);
    }

    #[test]
    fn seconds_converts_durations() {
        assert!((seconds(Duration::from_millis(1500)) - 1.5).abs() < f64::EPSILON);
        assert_eq!(seconds(Duration::from_secs(2)), 2.0);
    }

    #[test]
    fn config_enablement() {
        let disabled = Config::new(false, 0, None, Duration::from_secs(1), false);
        assert!(!disabled.is_enabled());
        let bdp = Config::new(true, 1024, None, Duration::from_secs(1), false);
        assert!(bdp.is_enabled());
        let keepalive = Config::new(
            false,
            0,
            Some(Duration::from_secs(1)),
            Duration::from_secs(1),
            false,
        );
        assert!(keepalive.is_enabled());
    }

    #[test]
    fn disabled_recorder_is_a_noop() {
        let recorder = disabled();
        recorder.record_data(10);
        recorder.record_non_data();
        assert!(!recorder.is_conn_closed());
        assert!(recorder.closed_notified().is_none());
        assert!(recorder.ensure_not_timed_out().is_ok());
        assert!(recorder.shared.is_none());
    }

    #[test]
    fn keep_alive_timeout_converts_to_error() {
        let err = KeepAliveTimedOut.crate_error();
        assert!(err.is_timeout());
        assert!(err.to_string().contains("http2 error"));
        let source = std::error::Error::source(&err).expect("source");
        assert!(source.to_string().contains("keep-alive timed out"));
        assert!(std::error::Error::source(&KeepAliveTimedOut).is_some());
    }

    #[tokio::test]
    async fn ponger_connection_state_notifies_waiters() {
        let ping_pong = build_ping_pong().await;
        let config = Config::new(
            false,
            0,
            Some(Duration::from_secs(60)),
            Duration::from_secs(5),
            true,
        );
        let timer = Time::Timer(ArcTimer::new(TokioTimer::new()));
        let (recorder, ponger) = channel(ping_pong, config, timer);
        assert!(!recorder.is_conn_closed());
        let _ = ponger.is_idle();
        let notified = recorder.closed_notified().expect("notifier");
        let handle = tokio::spawn(async move { notified.await });
        tokio::task::yield_now().await;
        ponger.mark_conn_closed();
        assert!(recorder.is_conn_closed());
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("notified")
            .expect("join");

        // A timed-out recorder rejects requests.
        recorder
            .shared
            .as_ref()
            .expect("shared")
            .is_keep_alive_timed_out
            .store(true, Ordering::Release);
        assert!(recorder.ensure_not_timed_out().is_err());
    }
}
