//! How much memory do idle connectors cost? Starts a stand-in mail server,
//! runs N copies of a connector until each sits in IDLE, and prints this
//! process's memory at each stage.
//!   cargo run --release -p sprite-wasm --example idle_memory -- <component.wasm> [N]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use sprite_wasm::{Grants, Ledger, MemoryBackend, Runtime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find(|l| l.starts_with("VmRSS:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("the component's path");
    let count: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(10);
    let wasm = std::fs::read(&path).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let idling = Arc::new(AtomicUsize::new(0));
    tokio::spawn({
        let idling = idling.clone();
        async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let idling = idling.clone();
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut lines = BufReader::new(read).lines();
                    write.write_all(b"* OK ready\r\n").await.ok();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let (tag, rest) = line.split_once(' ').unwrap_or((&line, ""));
                        let answer = match rest.split(' ').next().unwrap_or("") {
                            "SELECT" => format!("* OK [UIDVALIDITY 1] x\r\n{tag} OK\r\n"),
                            "IDLE" => {
                                idling.fetch_add(1, Ordering::SeqCst);
                                "+ idling\r\n".to_string()
                            }
                            _ => format!("{tag} OK\r\n"),
                        };
                        write.write_all(answer.as_bytes()).await.ok();
                    }
                });
            }
        }
    });

    println!("component: {} KiB on disk", wasm.len() / 1024);
    println!("start:                 {:>7} KiB", rss_kib());
    let runtime = Runtime::new().unwrap();
    println!("engine made:           {:>7} KiB", rss_kib());
    let started = Instant::now();
    let connector = runtime.load(&wasm).unwrap();
    println!(
        "component compiled:    {:>7} KiB   ({} ms to compile)",
        rss_kib(),
        started.elapsed().as_millis()
    );
    let before = rss_kib();

    for _ in 0..count {
        let mut backend = MemoryBackend::default();
        for (k, v) in [
            ("host", "127.0.0.1".to_string()),
            ("port", port.to_string()),
            ("user", "u".into()),
            ("password", "p".into()),
        ] {
            backend.secrets.insert(k.into(), v);
        }
        let grants = Grants {
            hosts: vec![format!("127.0.0.1:{port}")],
            writes: vec!["email".into()],
            memory: 32 << 20,
            download: 0,
            plain: true,
            home: Vec::new(),
        };
        let (runtime, connector) = (runtime.clone(), connector.clone());
        tokio::spawn(async move { runtime.run(&connector, grants, Arc::new(backend), Arc::new(Ledger::default())).await });
    }
    let started = Instant::now();
    while idling.load(Ordering::SeqCst) < count {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("{count} idle in {} ms", started.elapsed().as_millis());
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = rss_kib();
    println!("{count} connectors in IDLE: {:>7} KiB", after);
    println!("each idle connector:   {:>7} KiB", (after.saturating_sub(before)) / count as u64);
}
