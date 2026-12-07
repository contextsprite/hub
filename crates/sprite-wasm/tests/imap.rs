//! The IMAP connector, as a WebAssembly component, against a stand-in mail
//! server: it brings in what is there, holds IDLE open, and brings in new
//! mail when the server announces it. Build the component first:
//!   cd connectors/imap && cargo build --release --target wasm32-wasip2

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sprite_wasm::{Grants, Ledger, MemoryBackend, Runtime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;

fn component() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../connectors/imap/target/wasm32-wasip2/release/sprite_connector_imap.wasm"
    );
    std::fs::read(path).expect("build the IMAP connector first; see the top of this file")
}

#[derive(Default)]
struct Mailbox {
    /// (uid, subject)
    mails: Mutex<Vec<(u64, String)>>,
    /// What the server was told, without the password.
    heard: Mutex<Vec<String>>,
    arrived: Notify,
    idling: Notify,
}

impl Mailbox {
    fn deliver(&self, subject: &str) {
        let mut mails = self.mails.lock().unwrap();
        let uid = mails.last().map(|m| m.0 + 1).unwrap_or(1);
        mails.push((uid, subject.to_string()));
        drop(mails);
        self.arrived.notify_one();
    }
}

/// A mail server that knows one account and the commands the connector uses.
async fn serve(listener: TcpListener, mailbox: Arc<Mailbox>) {
    loop {
        let Ok((socket, _)) = listener.accept().await else { return };
        let mailbox = mailbox.clone();
        tokio::spawn(async move {
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"* OK stand-in ready\r\n").await.ok();
            while let Ok(Some(line)) = lines.next_line().await {
                let (tag, rest) = line.split_once(' ').unwrap_or((&line, ""));
                let verb = rest.split(' ').next().unwrap_or("").to_string();
                mailbox.heard.lock().unwrap().push(verb.clone());
                let answer = match verb.as_str() {
                    "LOGIN" if rest == r#"LOGIN "samira@example.org" "app \"pass\"""# => format!("{tag} OK hello\r\n"),
                    "LOGIN" => format!("{tag} NO wrong name or password\r\n"),
                    "SELECT" => format!("* 2 EXISTS\r\n* OK [UIDVALIDITY 7] fine\r\n{tag} OK [READ-WRITE] done\r\n"),
                    "UID" => {
                        let from: u64 = rest.split(' ').nth(2).and_then(|r| r.split(':').next()).and_then(|n| n.parse().ok()).unwrap();
                        let mails = mailbox.mails.lock().unwrap().clone();
                        let mut out = String::new();
                        // Like a real server, `n:*` always includes the last message.
                        let last = mails.last().map(|m| m.0).unwrap_or(0);
                        for (uid, subject) in mails.iter().filter(|m| m.0 >= from || m.0 == last) {
                            let head =
                                format!("From: Samira <samira@example.org>\r\nSubject: {subject}\r\n continued\r\nMessage-ID: <{uid}@example.org>\r\n\r\n");
                            out += &format!(
                                "* {uid} FETCH (UID {uid} RFC822.SIZE 1234 INTERNALDATE \"01-Dec-2026 10:00:00 +0000\" BODY[HEADER.FIELDS (FROM TO SUBJECT DATE MESSAGE-ID)] {{{}}}\r\n{head})\r\n",
                                head.len()
                            );
                        }
                        format!("{out}{tag} OK fetched\r\n")
                    }
                    "IDLE" => {
                        write.write_all(b"+ idling\r\n").await.ok();
                        mailbox.idling.notify_one();
                        tokio::select! {
                            _ = mailbox.arrived.notified() => {
                                write.write_all(b"* 3 EXISTS\r\n").await.ok();
                                let done = lines.next_line().await.ok().flatten().unwrap_or_default();
                                assert_eq!(done, "DONE");
                            }
                            done = lines.next_line() => {
                                assert_eq!(done.ok().flatten().as_deref(), Some("DONE"));
                                mailbox.heard.lock().unwrap().push("DONE unasked".into());
                            }
                        }
                        format!("{tag} OK idle over\r\n")
                    }
                    "LOGOUT" => format!("* BYE\r\n{tag} OK bye\r\n"),
                    _ => format!("{tag} BAD what\r\n"),
                };
                write.write_all(answer.as_bytes()).await.ok();
            }
        });
    }
}

struct Setup {
    runtime: Runtime,
    connector: sprite_wasm::Loaded,
    mailbox: Arc<Mailbox>,
    port: u16,
}

async fn setup() -> Setup {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mailbox = Arc::new(Mailbox::default());
    mailbox.mails.lock().unwrap().extend([(1, "First".to_string()), (2, "Second".to_string())]);
    tokio::spawn(serve(listener, mailbox.clone()));
    let runtime = Runtime::new().unwrap();
    let connector = runtime.load(&component()).unwrap();
    Setup {
        runtime,
        connector,
        mailbox,
        port,
    }
}

fn backend(port: u16, more: &[(&str, &str)]) -> Arc<MemoryBackend> {
    let mut backend = MemoryBackend::default();
    let port = port.to_string();
    for (k, v) in [
        ("host", "127.0.0.1"),
        ("port", port.as_str()),
        ("user", "samira@example.org"),
        ("password", "app \"pass\""),
    ]
    .iter()
    .chain(more)
    {
        backend.secrets.insert(k.to_string(), v.to_string());
    }
    Arc::new(backend)
}

fn grants(port: u16) -> Grants {
    Grants {
        hosts: vec![format!("127.0.0.1:{port}")],
        writes: vec!["email".into()],
        memory: 32 << 20,
        plain: true,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_lands_and_idle_brings_in_what_arrives_later() {
    let s = setup().await;
    let backend = backend(s.port, &[("rounds", "3")]);
    let ledger = Arc::new(Ledger::default());
    let run = tokio::spawn({
        let (runtime, connector, backend, ledger, grants) = (s.runtime.clone(), s.connector.clone(), backend.clone(), ledger.clone(), grants(s.port));
        async move { runtime.run(&connector, grants, backend, ledger).await }
    });

    // What was already there lands, and the connector settles into IDLE.
    tokio::time::timeout(Duration::from_secs(20), s.mailbox.idling.notified())
        .await
        .expect("the connector reached IDLE");
    {
        let items = backend.items.lock().unwrap();
        assert_eq!(
            items.iter().map(|(k, i)| (k.as_str(), i.id.as_str())).collect::<Vec<_>>(),
            [("email", "7-1"), ("email", "7-2")]
        );
        assert!(items[0].1.json.contains(r#""subject":"First continued""#), "{}", items[0].1.json);
        assert!(items[0].1.json.contains(r#""from":"Samira <samira@example.org>""#));
        assert!(items[0].1.json.contains(r#""size":1234"#));
    }

    // It is still holding the connection a moment later, having done nothing more.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!run.is_finished());
    assert_eq!(backend.items.lock().unwrap().len(), 2);

    // New mail: the server says so on the open connection, and it lands.
    s.mailbox.deliver("Third");
    tokio::time::timeout(Duration::from_secs(20), s.mailbox.idling.notified())
        .await
        .expect("back in IDLE");
    assert_eq!(backend.items.lock().unwrap().last().unwrap().1.id, "7-3");
    assert_eq!(backend.state.lock().unwrap().get("seen_uid").map(String::as_str), Some("3"));

    // A stir with nothing new writes nothing twice.
    s.mailbox.arrived.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("the run ends")
        .unwrap()
        .unwrap();
    assert_eq!(result, Ok(()));
    assert_eq!(backend.items.lock().unwrap().len(), 3);
    assert_eq!(backend.log.lock().unwrap().as_slice(), ["2 new in INBOX", "1 new in INBOX"]);

    // Every byte was counted on its way through the host.
    assert!(
        ledger.sent.load(Ordering::Relaxed) > 100 && ledger.received.load(Ordering::Relaxed) > 400,
        "{ledger:?}"
    );
    assert!(!s.mailbox.heard.lock().unwrap().contains(&"DONE unasked".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_is_renewed_before_a_server_would_drop_it() {
    let s = setup().await;
    let backend = backend(s.port, &[("rounds", "2"), ("idle_secs", "1")]);
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        s.runtime.run(&s.connector, grants(s.port), backend.clone(), Arc::default()),
    )
    .await
    .expect("the run ends")
    .unwrap();
    assert_eq!(result, Ok(()));
    assert!(s.mailbox.heard.lock().unwrap().contains(&"DONE unasked".to_string()));
    assert_eq!(backend.items.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connector_reaches_only_what_it_was_granted() {
    let s = setup().await;

    // Another host, or another port on the same host.
    let mut elsewhere = grants(s.port);
    elsewhere.hosts = vec!["127.0.0.1:1".into(), "example.org:993".into()];
    let backend1 = backend(s.port, &[("rounds", "1")]);
    let result = s.runtime.run(&s.connector, elsewhere, backend1.clone(), Arc::default()).await.unwrap();
    assert_eq!(result, Err(format!("this connector is not allowed to reach 127.0.0.1:{}", s.port)));
    assert!(s.mailbox.heard.lock().unwrap().is_empty(), "nothing was sent");

    // A type it may not write.
    let mut no_write = grants(s.port);
    no_write.writes = vec!["note".into()];
    let backend2 = backend(s.port, &[("rounds", "1")]);
    let result = s.runtime.run(&s.connector, no_write, backend2.clone(), Arc::default()).await.unwrap();
    assert_eq!(result, Err("this connector is not allowed to write email items".into()));
    assert!(backend2.items.lock().unwrap().is_empty());

    // A wrong password comes back as words, without the password in them.
    let backend3 = backend(s.port, &[("rounds", "1"), ("password", "nope-secret")]);
    let result = s.runtime.run(&s.connector, grants(s.port), backend3, Arc::default()).await.unwrap();
    let text = result.unwrap_err();
    assert!(text.contains("refused LOGIN") && !text.contains("nope-secret"), "{text}");
}
