//! Multi-process CDP load balancer.
//!
//! The parent owns the public port and forwards each TCP connection to one
//! child `hpxless --worker` process. A Chromium client's `/json` discovery
//! request is pinned to worker 0; WebSocket connections are balanced
//! round-robin. Each worker has its own V8 process, so one crashed page cannot
//! take down the other workers.

use std::{
    net::{SocketAddr, TcpStream},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use eyre::{Context, eyre};

use crate::cli::Cli;

struct Children(Vec<Child>);

impl Drop for Children {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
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
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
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
        if std::time::Instant::now() >= deadline {
            return Err(eyre!("worker on {addr} did not become ready in 30s"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Start `cli.workers` child servers and proxy the public port to them.
pub(crate) fn run(cli: &Cli) -> eyre::Result<()> {
    let workers = cli.workers.max(1);
    let first_port = u32::from(cli.port) + 1;
    let last_port = first_port + u32::from(workers) - 1;
    if last_port > u32::from(u16::MAX) {
        return Err(eyre!("port {} + {workers} workers exceeds 65535", cli.port));
    }

    let exe = std::env::current_exe().wrap_err("resolve hpxless executable")?;
    let mut children = Children(Vec::with_capacity(workers as usize));
    let mut worker_addrs = Vec::with_capacity(workers as usize);
    for index in 0..workers {
        let port = cli.port + 1 + index;
        let mut child = Command::new(&exe)
            .args(child_args(cli, port))
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .wrap_err_with(|| format!("spawn worker on port {port}"))?;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        wait_for_worker(addr, &mut child)?;
        worker_addrs.push(addr);
        children.0.push(child);
    }

    println!("hpxless {}", env!("CARGO_PKG_VERSION"));
    println!("  workers: {workers}");
    println!("  port:    {}", cli.port);
    println!("Listening on ws://127.0.0.1:{}", cli.port);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", cli.port)).await?;
        let next = std::sync::Arc::new(AtomicUsize::new(0));
        loop {
            let (mut client, _) = tokio::select! {
                accepted = listener.accept() => accepted?,
                _ = tokio::signal::ctrl_c() => break,
            };
            let worker_addrs = worker_addrs.clone();
            let next = std::sync::Arc::clone(&next);
            tokio::spawn(async move {
                let mut peek = [0u8; 512];
                let n = match client.peek(&mut peek).await {
                    Ok(n) => n,
                    Err(_) => return,
                };
                let request = String::from_utf8_lossy(&peek[..n]);
                let index =
                    if request.starts_with("GET /json") || request.starts_with("GET /devtools") {
                        0
                    } else {
                        next.fetch_add(1, Ordering::Relaxed) % worker_addrs.len()
                    };
                let Ok(mut upstream) = tokio::net::TcpStream::connect(worker_addrs[index]).await
                else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
        Ok::<(), std::io::Error>(())
    })?;

    drop(children);
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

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
}
