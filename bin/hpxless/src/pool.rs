//! Multi-process CDP load balancer with worker recycling.
//!
//! The parent owns the public port and forwards each TCP connection to one
//! child `hpxless --worker` process. A Chromium client's `/json` discovery
//! request is pinned to worker 0; WebSocket connections are balanced
//! round-robin. Workers can be replaced after a connection, age or RSS limit;
//! the replaced child keeps serving its live connections until the drain
//! deadline, while new connections go to the replacement.

use std::{
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use eyre::{Context, eyre};

use crate::cli::Cli;

struct WorkerPolicy {
    max_connections: Option<usize>,
    max_rss_mb: Option<u64>,
    max_age: Option<Duration>,
    drain_timeout: Duration,
}

impl WorkerPolicy {
    fn from_cli(cli: &Cli) -> Self {
        Self {
            max_connections: cli.worker_max_connections.filter(|value| *value > 0),
            max_rss_mb: cli.worker_max_rss.filter(|value| *value > 0),
            max_age: cli
                .worker_max_age
                .filter(|value| *value > 0)
                .map(Duration::from_secs),
            drain_timeout: Duration::from_secs(cli.worker_drain_timeout),
        }
    }

    fn should_recycle(&self, metrics: &SlotMetrics) -> bool {
        self.max_connections
            .is_some_and(|limit| metrics.connections >= limit)
            || self.max_age.is_some_and(|limit| metrics.age >= limit)
            || self
                .max_rss_mb
                .zip(metrics.rss_mb)
                .is_some_and(|(limit, rss)| rss >= limit)
    }
}

#[derive(Debug, Clone, Copy)]
struct SlotMetrics {
    connections: usize,
    age: Duration,
    rss_mb: Option<u64>,
}

struct WorkerSlot {
    addr: SocketAddr,
    child: Child,
    /// Total CDP connections served (not just concurrent); recycling is based
    /// on this cumulative count, matching the CLI wording.
    served: Arc<AtomicUsize>,
    started: Instant,
}

struct RetiredWorker {
    child: Child,
    deadline: Instant,
}

struct WorkerPool {
    slots: Vec<WorkerSlot>,
    retired: Vec<RetiredWorker>,
    next_port: u16,
    exe: PathBuf,
    policy: WorkerPolicy,
}

struct SlotHandle {
    addr: SocketAddr,
}

impl WorkerPool {
    fn start(cli: &Cli) -> eyre::Result<Self> {
        let exe = std::env::current_exe().wrap_err("resolve hpxless executable")?;
        let workers = cli.workers.max(1);
        let first_port = u32::from(cli.port) + 1;
        let last_port = first_port + u32::from(workers) - 1;
        if last_port > u32::from(u16::MAX) {
            return Err(eyre!("port {} + {workers} workers exceeds 65535", cli.port));
        }
        let mut slots = Vec::with_capacity(workers as usize);
        for index in 0..workers {
            let port = cli.port + 1 + index;
            slots.push(spawn_slot(&exe, cli, port)?);
        }
        Ok(Self {
            slots,
            retired: Vec::new(),
            next_port: cli.port + 1 + workers,
            exe,
            policy: WorkerPolicy::from_cli(cli),
        })
    }

    fn metrics(&self, index: usize) -> SlotMetrics {
        let slot = &self.slots[index];
        SlotMetrics {
            connections: slot.served.load(Ordering::Relaxed),
            age: slot.started.elapsed(),
            rss_mb: self
                .policy
                .max_rss_mb
                .and_then(|_| resident_rss_mb(slot.child.id())),
        }
    }

    fn recycle_if_needed(&mut self, cli: &Cli, index: usize) -> bool {
        let metrics = self.metrics(index);
        if !self.policy.should_recycle(&metrics) {
            return false;
        }
        let replacement_port = self.next_port;
        if replacement_port == u16::MAX {
            tracing::warn!("worker recycle skipped: no port available");
            return false;
        }
        let replacement = match spawn_slot(&self.exe, cli, replacement_port) {
            Ok(slot) => slot,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    port = replacement_port,
                    "worker replacement failed; keeping the old worker"
                );
                return false;
            }
        };
        self.next_port = replacement_port + 1;

        let old = std::mem::replace(&mut self.slots[index], replacement);
        tracing::info!(
            old_port = old.addr.port(),
            new_port = replacement_port,
            connections = metrics.connections,
            age_secs = metrics.age.as_secs(),
            rss_mb = metrics.rss_mb,
            "recycled CDP worker"
        );
        self.retired.push(RetiredWorker {
            child: old.child,
            deadline: Instant::now() + self.policy.drain_timeout,
        });
        true
    }

    fn pick(&mut self, cli: &Cli, next: &AtomicUsize, pinned: bool) -> Option<SlotHandle> {
        let count = self.slots.len();
        for _ in 0..count {
            let index = if pinned {
                0
            } else {
                next.fetch_add(1, Ordering::Relaxed) % count
            };
            let _ = self.recycle_if_needed(cli, index);
            let slot = &self.slots[index];
            let connections = slot.served.load(Ordering::Relaxed);
            if self
                .policy
                .max_connections
                .is_none_or(|limit| connections < limit)
            {
                slot.served.fetch_add(1, Ordering::Relaxed);
                return Some(SlotHandle { addr: slot.addr });
            }
        }
        None
    }

    fn reap_retired(&mut self) {
        let now = Instant::now();
        self.retired.retain_mut(|worker| {
            let exited = worker.child.try_wait().ok().flatten().is_some();
            if exited {
                return false;
            }
            if now >= worker.deadline {
                tracing::info!(
                    pid = worker.child.id(),
                    "retired CDP worker drain deadline elapsed; killing it"
                );
                let _ = worker.child.kill();
                let _ = worker.child.wait();
                return false;
            }
            true
        });
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            let _ = slot.child.kill();
            let _ = slot.child.wait();
        }
        for worker in &mut self.retired {
            let _ = worker.child.kill();
            let _ = worker.child.wait();
        }
    }
}

fn spawn_slot(exe: &std::path::Path, cli: &Cli, port: u16) -> eyre::Result<WorkerSlot> {
    let mut child = Command::new(exe)
        .args(child_args(cli, port))
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .wrap_err_with(|| format!("spawn worker on port {port}"))?;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    wait_for_worker(addr, &mut child)?;
    Ok(WorkerSlot {
        addr,
        child,
        served: Arc::new(AtomicUsize::new(0)),
        started: Instant::now(),
    })
}

fn child_args(cli: &Cli, port: u16) -> Vec<String> {
    let mut args = vec![
        "--worker".to_string(),
        "--port".to_string(),
        port.to_string(),
        "--profile".to_string(),
        cli.profile.as_str().to_string(),
        "--max-connections".to_string(),
        cli.max_connections.to_string(),
        "--command-timeout".to_string(),
        cli.command_timeout.to_string(),
        "--log-level".to_string(),
        cli.log_level.clone(),
        "--advertise-port".to_string(),
        cli.port.to_string(),
    ];
    if cli.stealth {
        args.push("--stealth".to_string());
    }
    if cli.allow_private_network {
        args.push("--allow-private-network".to_string());
    }
    if let Some(proxy) = &cli.proxy {
        args.push("--proxy".to_string());
        args.push(proxy.clone());
    }
    if !cli.block.is_empty() {
        args.push("--block".to_string());
        args.push(cli.block.join(","));
    }
    if let Some(url) = &cli.url {
        args.push("--url".to_string());
        args.push(url.clone());
    }
    args
}

fn wait_for_worker(addr: SocketAddr, child: &mut Child) -> eyre::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
            use std::io::Write as _;
            let _ = stream.write_all(
                b"GET /json/version HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            );
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            return Err(eyre!("worker on {addr} exited before ready: {status}"));
        }
        if Instant::now() >= deadline {
            return Err(eyre!("worker on {addr} did not become ready in 30s"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn resident_rss_mb(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
        Some(pages * 4 / 1024)
    }
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let kb = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u64>()
            .ok()?;
        Some(kb / 1024)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Start `cli.workers` child servers and proxy the public port to them.
pub(crate) fn run(cli: &Cli) -> eyre::Result<()> {
    let workers = cli.workers.max(1);
    let mut pool = WorkerPool::start(cli)?;

    println!("hpxless {}", env!("CARGO_PKG_VERSION"));
    println!("  workers: {workers}");
    println!("  port:    {}", cli.port);
    println!("Listening on ws://127.0.0.1:{}", cli.port);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", cli.port)).await?;
        let next = Arc::new(AtomicUsize::new(0));
        let mut reaper = tokio::time::interval(Duration::from_secs(1));
        loop {
            let (mut client, _) = tokio::select! {
                accepted = listener.accept() => accepted?,
                _ = tokio::signal::ctrl_c() => break,
                _ = reaper.tick() => {
                    pool.reap_retired();
                    continue;
                }
            };
            let mut peek = [0u8; 512];
            let n = match client.peek(&mut peek).await {
                Ok(n) => n,
                Err(_) => continue,
            };
            let request = String::from_utf8_lossy(&peek[..n]);
            let pinned =
                request.starts_with("GET /json") || request.starts_with("GET /devtools");
            let Some(handle) = pool.pick(cli, &next, pinned) else {
                use tokio::io::AsyncWriteExt as _;
                let _ = client
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = client.shutdown().await;
                continue;
            };
            pool.reap_retired();
            tokio::spawn(async move {
                let Ok(mut upstream) = tokio::net::TcpStream::connect(handle.addr).await else {
                    return;
                };
                let _guard = handle;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
        Ok::<(), std::io::Error>(())
    })?;

    drop(pool);
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn policy_recycles_on_connection_age_and_rss_limits() {
        let policy = WorkerPolicy {
            max_connections: Some(2),
            max_rss_mb: Some(256),
            max_age: Some(Duration::from_secs(60)),
            drain_timeout: Duration::from_secs(5),
        };
        assert!(policy.should_recycle(&SlotMetrics {
            connections: 2,
            age: Duration::ZERO,
            rss_mb: Some(10),
        }));
        assert!(policy.should_recycle(&SlotMetrics {
            connections: 0,
            age: Duration::from_secs(61),
            rss_mb: Some(10),
        }));
        assert!(policy.should_recycle(&SlotMetrics {
            connections: 0,
            age: Duration::ZERO,
            rss_mb: Some(300),
        }));
        assert!(!policy.should_recycle(&SlotMetrics {
            connections: 1,
            age: Duration::from_secs(10),
            rss_mb: Some(100),
        }));
    }

    #[test]
    fn child_args_forward_worker_flags() {
        let cli = Cli::parse_from([
            "hpxless",
            "--workers",
            "2",
            "--port",
            "9300",
            "--stealth",
            "--block",
            "image,media",
            "--allow-private-network",
        ]);
        let args = child_args(&cli, 9301);
        assert!(args.windows(2).any(|pair| pair == ["--worker", "--port"]));
        assert!(args.windows(2).any(|pair| pair == ["9301", "--profile"]));
        assert!(args.iter().any(|arg| arg == "--stealth"));
        assert!(args.iter().any(|arg| arg == "image,media"));
        assert!(args.iter().any(|arg| arg == "--allow-private-network"));
    }

    #[test]
    fn resident_rss_is_available_for_the_current_process() {
        assert!(resident_rss_mb(std::process::id()).is_some());
    }
}

#[cfg(test)]
mod extra_tests {
    use std::process::{Command, Stdio};

    use clap::Parser;

    use super::*;

    fn cli(args: &[&str]) -> Cli {
        let mut full = vec!["hpxless"];
        full.extend_from_slice(args);
        Cli::parse_from(full)
    }

    fn fake_slot(port: u16, served: usize) -> WorkerSlot {
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("child");
        WorkerSlot {
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            child,
            served: Arc::new(AtomicUsize::new(served)),
            started: Instant::now(),
        }
    }

    #[test]
    fn policy_from_cli_and_recycle_rules() {
        let policy_cli = cli(&[
            "--worker-max-connections",
            "3",
            "--worker-max-rss",
            "100",
            "--worker-max-age",
            "60",
            "--worker-drain-timeout",
            "5",
        ]);
        let policy = WorkerPolicy::from_cli(&policy_cli);
        assert_eq!(policy.max_connections, Some(3));
        assert_eq!(policy.max_rss_mb, Some(100));
        assert_eq!(policy.max_age, Some(Duration::from_secs(60)));
        assert_eq!(policy.drain_timeout, Duration::from_secs(5));

        let metrics = SlotMetrics {
            connections: 3,
            age: Duration::from_secs(60),
            rss_mb: Some(100),
        };
        assert!(policy.should_recycle(&metrics));
        assert!(!policy.should_recycle(&SlotMetrics {
            connections: 0,
            age: Duration::ZERO,
            rss_mb: Some(1),
        }));

        let disabled = WorkerPolicy::from_cli(&cli(&[
            "--worker-max-connections",
            "0",
            "--worker-max-rss",
            "0",
            "--worker-max-age",
            "0",
        ]));
        assert!(disabled.max_connections.is_none());
        assert!(disabled.max_rss_mb.is_none());
        assert!(disabled.max_age.is_none());
        assert!(!disabled.should_recycle(&SlotMetrics {
            connections: usize::MAX,
            age: Duration::from_secs(u64::MAX),
            rss_mb: Some(u64::MAX),
        }));
    }

    #[test]
    fn child_args_include_all_options() {
        let base_cli = cli(&[
            "--port",
            "9222",
            "--profile",
            "firefox",
            "--max-connections",
            "7",
            "--command-timeout",
            "9",
            "--log-level",
            "debug",
            "--stealth",
            "--allow-private-network",
            "--proxy",
            "http://127.0.0.1:8080",
            "--block",
            "image,script",
            "--url",
            "https://example.com/",
        ]);
        let args = child_args(&base_cli, 9223);
        for expected in [
            "--worker",
            "--port",
            "9223",
            "--profile",
            "firefox",
            "--max-connections",
            "7",
            "--command-timeout",
            "9",
            "--log-level",
            "debug",
            "--advertise-port",
            "9222",
            "--stealth",
            "--allow-private-network",
            "--proxy",
            "http://127.0.0.1:8080",
            "--block",
            "image,script",
            "--url",
            "https://example.com/",
        ] {
            assert!(args.iter().any(|arg| arg == expected), "missing {expected}");
        }

        let minimal = child_args(&cli(&[]), 9223);
        assert!(!minimal.iter().any(|arg| arg == "--stealth"));
        assert!(!minimal.iter().any(|arg| arg == "--proxy"));
    }

    #[test]
    fn worker_readiness_and_rss() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let addr = listener.local_addr().expect("addr");
        let mut child = Command::new("sleep").arg("30").spawn().expect("child");
        wait_for_worker(addr, &mut child).expect("ready");
        let _ = child.kill();
        let _ = child.wait();

        let mut exited = Command::new("false").spawn().expect("child");
        let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let closed_addr = closed.local_addr().expect("addr");
        drop(closed);
        assert!(wait_for_worker(closed_addr, &mut exited).is_err());

        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(resident_rss_mb(std::process::id()).is_some());
        }
    }

    #[test]
    fn pick_round_robins_and_enforces_limits() {
        let cli = cli(&[]);
        let policy = WorkerPolicy {
            max_connections: Some(2),
            max_rss_mb: None,
            max_age: None,
            drain_timeout: Duration::from_secs(1),
        };
        let mut pool = WorkerPool {
            slots: vec![fake_slot(10001, 0), fake_slot(10002, 0)],
            retired: Vec::new(),
            next_port: 10003,
            exe: PathBuf::new(),
            policy,
        };
        let next = AtomicUsize::new(0);
        let first = pool.pick(&cli, &next, false).expect("first");
        let second = pool.pick(&cli, &next, false).expect("second");
        assert_ne!(first.addr, second.addr);
        assert!(pool.pick(&cli, &next, false).is_some());
        assert!(pool.pick(&cli, &next, false).is_some());
        assert!(pool.pick(&cli, &next, false).is_none());

        // Pinned picks always target slot 0 and respect its own cap.
        let mut pinned_pool = WorkerPool {
            slots: vec![fake_slot(10011, 0), fake_slot(10012, 0)],
            retired: Vec::new(),
            next_port: 10013,
            exe: PathBuf::new(),
            policy: WorkerPolicy {
                max_connections: Some(1),
                max_rss_mb: None,
                max_age: None,
                drain_timeout: Duration::from_secs(1),
            },
        };
        let next = AtomicUsize::new(0);
        assert_eq!(
            pinned_pool
                .pick(&cli, &next, true)
                .expect("pinned")
                .addr
                .port(),
            10011
        );
        assert!(pinned_pool.pick(&cli, &next, true).is_none());
    }

    #[test]
    fn retired_workers_are_reaped() {
        let mut pool = WorkerPool {
            slots: Vec::new(),
            retired: vec![
                RetiredWorker {
                    child: Command::new("sleep").arg("30").spawn().expect("child"),
                    deadline: Instant::now() - Duration::from_secs(1),
                },
                RetiredWorker {
                    child: Command::new("sleep").arg("30").spawn().expect("child"),
                    deadline: Instant::now() + Duration::from_secs(30),
                },
            ],
            next_port: 10020,
            exe: PathBuf::new(),
            policy: WorkerPolicy {
                max_connections: None,
                max_rss_mb: None,
                max_age: None,
                drain_timeout: Duration::from_secs(1),
            },
        };
        pool.reap_retired();
        assert_eq!(pool.retired.len(), 1);
    }

    #[test]
    fn recycle_skips_without_a_port_or_a_working_replacement() {
        let cli = cli(&["--worker-max-connections", "1"]);
        let policy = WorkerPolicy::from_cli(&cli);

        let mut pool = WorkerPool {
            slots: vec![fake_slot(10031, 1)],
            retired: Vec::new(),
            next_port: u16::MAX,
            exe: PathBuf::new(),
            policy: WorkerPolicy::from_cli(&cli),
        };
        assert!(!pool.recycle_if_needed(&cli, 0));
        assert!(pool.retired.is_empty());

        let mut pool = WorkerPool {
            slots: vec![fake_slot(10032, 1)],
            retired: Vec::new(),
            next_port: 10033,
            exe: PathBuf::from("/nonexistent/hpxless"),
            policy,
        };
        assert!(!pool.recycle_if_needed(&cli, 0));
        assert!(pool.retired.is_empty());

        let metrics = pool.metrics(0);
        assert_eq!(metrics.connections, 1);
        assert!(metrics.age >= Duration::ZERO);
        assert_eq!(metrics.rss_mb, None);
    }

    #[test]
    fn metrics_collect_rss_when_the_policy_enables_it() {
        let cli = cli(&["--worker-max-rss", "1024"]);
        let pool = WorkerPool {
            slots: vec![fake_slot(10041, 4)],
            retired: Vec::new(),
            next_port: 10042,
            exe: PathBuf::new(),
            policy: WorkerPolicy::from_cli(&cli),
        };
        let metrics = pool.metrics(0);
        assert_eq!(metrics.connections, 4);
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(metrics.rss_mb.is_some());
        }
    }
}
