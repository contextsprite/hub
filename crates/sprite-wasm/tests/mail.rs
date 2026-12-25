//! The mail connector, as a WebAssembly component, against a stand-in mail
//! server. Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sprite_wasm::standin::{MailServer, message};
use sprite_wasm::{Grants, Ledger, MemoryBackend, Runtime};

const USER: &str = "noor@example.org";
const PASSWORD: &str = "app \"pass\"";

fn component() -> Vec<u8> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/connectors/mail.wasm");
    std::fs::read(path).expect("fetch the plugins first: scripts/fetch-plugins.sh")
}

struct Setup {
    runtime: Runtime,
    connector: sprite_wasm::Loaded,
    server: MailServer,
}

async fn setup() -> Setup {
    let server = MailServer::start(USER, PASSWORD, &[message("First", "Hello there."), message("Second", "The boiler is fixed.")]).await;
    let runtime = Runtime::new().unwrap();
    let connector = runtime.load(&component()).unwrap();
    Setup { runtime, connector, server }
}

fn backend(server: &MailServer, more: &[(&str, &str)]) -> Arc<MemoryBackend> {
    let mut backend = MemoryBackend::default();
    let (imap, smtp) = (server.imap_port.to_string(), server.smtp_port.to_string());
    let base = [
        ("imap_host", "127.0.0.1"),
        ("imap_port", imap.as_str()),
        ("smtp_host", "127.0.0.1"),
        ("smtp_port", smtp.as_str()),
        ("user", USER),
        ("password", PASSWORD),
        ("name", "Noor"),
        // These are about the folder it watches; the list of the year's mail is tried in the hub's own tests.
        ("list_days", "0"),
    ];
    for (k, v) in base.iter().chain(more) {
        backend.secrets.insert(k.to_string(), v.to_string());
    }
    Arc::new(backend)
}

fn grants(server: &MailServer) -> Grants {
    Grants {
        hosts: vec![format!("127.0.0.1:{}", server.imap_port), format!("127.0.0.1:{}", server.smtp_port)],
        writes: vec!["email".into()],
        memory: 48 << 20,
        download: 0,
        plain: true,
        home: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_lands_and_idle_brings_in_what_arrives_later() {
    let s = setup().await;
    let backend = backend(&s.server, &[("rounds", "3")]);
    let ledger = Arc::new(Ledger::default());
    let run = tokio::spawn({
        let (runtime, connector, backend, ledger, grants) = (s.runtime.clone(), s.connector.clone(), backend.clone(), ledger.clone(), grants(&s.server));
        async move { runtime.run(&connector, grants, backend, ledger).await }
    });
    let mailbox = &s.server.mailbox;

    // What was already there lands, and the connector settles into IDLE.
    tokio::time::timeout(Duration::from_secs(20), mailbox.idling.notified())
        .await
        .expect("the connector reached IDLE");
    {
        let items = backend.items.lock().unwrap();
        assert_eq!(
            items.iter().map(|(k, i)| (k.as_str(), i.id.as_str(), i.title.as_str())).collect::<Vec<_>>(),
            [("email", "7-1", "First"), ("email", "7-2", "Second")]
        );
        let second: serde_json::Value = serde_json::from_str(&items[1].1.json).unwrap();
        assert_eq!(second["from"][0]["name"], "Samira Haddad");
        assert_eq!(second["from"][0]["address"], "samira@example.org");
        assert_eq!(second["text"], "The boiler is fixed.");
        assert_eq!(second["message_id"], "second@example.org");
        assert_eq!(second["unread"], true);
        assert_eq!(items[1].1.at, 1796119200);
        assert!(items[1].1.text.contains("Samira Haddad") && items[1].1.text.contains("boiler"));
    }

    // It is still holding the connection a moment later, having done nothing more.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!run.is_finished());

    // New mail: the server says so on the open connection, and it lands.
    // Its subject and body are not plain ASCII on the wire.
    mailbox.deliver(
        "From: =?utf-8?B?U2FtaXJhIEhhZGRhZA==?= <samira@example.org>\r\nSubject: =?utf-8?Q?Caf=C3=A9_on_Friday=3F?=\r\nContent-Type: text/plain; charset=iso-8859-1\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nSee you at the caf=E9.\r\n",
    );
    tokio::time::timeout(Duration::from_secs(20), mailbox.idling.notified())
        .await
        .expect("back in IDLE");
    {
        let items = backend.items.lock().unwrap();
        let third = &items.last().unwrap().1;
        assert_eq!((third.id.as_str(), third.title.as_str()), ("7-3", "Café on Friday?"));
        assert!(third.json.contains("See you at the café."), "{}", third.json);
    }
    assert_eq!(backend.state.lock().unwrap().get("seen_uid").map(String::as_str), Some("3"));

    // A stir with nothing new writes nothing twice.
    mailbox.stir();
    let result = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("the run ends")
        .unwrap()
        .unwrap();
    assert_eq!(result, Ok(()));
    assert_eq!(backend.items.lock().unwrap().len(), 3);
    assert_eq!(
        backend.log.lock().unwrap().as_slice(),
        ["signed in, watching INBOX", "2 new in INBOX", "1 new in INBOX"]
    );

    // Every byte was counted on its way through the host; nothing was changed on the server.
    assert!(
        ledger.sent.load(Ordering::Relaxed) > 100 && ledger.received.load(Ordering::Relaxed) > 400,
        "{ledger:?}"
    );
    assert!(!mailbox.heard("DONE unasked") && !mailbox.heard("SELECT") && mailbox.heard("EXAMINE"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_sync_takes_only_the_newest_and_a_long_message_is_clipped() {
    let mut mails: Vec<String> = (1..=30).map(|n| message(&format!("Number {n}"), "Short.")).collect();
    mails.push(message("Long", &"All work and no play. ".repeat(20_000)));
    let server = MailServer::start(USER, PASSWORD, &mails).await;
    let runtime = Runtime::new().unwrap();
    let connector = runtime.load(&component()).unwrap();
    let backend = backend(&server, &[("rounds", "1"), ("first_sync", "12")]);
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        runtime.run(&connector, grants(&server), backend.clone(), Arc::default()),
    )
    .await
    .expect("the run ends")
    .unwrap();
    assert_eq!(result, Ok(()));
    let items = backend.items.lock().unwrap();
    assert_eq!(items.len(), 12);
    assert_eq!(items[0].1.title, "Number 20");
    let long: serde_json::Value = serde_json::from_str(&items[11].1.json).unwrap();
    assert_eq!(long["clipped"], true);
    assert_eq!(long["text"].as_str().unwrap().len(), 32 * 1024);
    assert!(long["size"].as_u64().unwrap() > 400_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_is_renewed_before_a_server_would_drop_it() {
    let s = setup().await;
    let backend = backend(&s.server, &[("rounds", "2"), ("idle_secs", "1")]);
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        s.runtime.run(&s.connector, grants(&s.server), backend.clone(), Arc::default()),
    )
    .await
    .expect("the run ends")
    .unwrap();
    assert_eq!(result, Ok(()));
    assert!(s.server.mailbox.heard("DONE unasked"));
    assert_eq!(backend.items.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_is_sent_over_smtp() {
    let s = setup().await;
    let backend = backend(&s.server, &[]);
    let act = |input: serde_json::Value| {
        let (runtime, connector, grants, backend) = (s.runtime.clone(), s.connector.clone(), grants(&s.server), backend.clone());
        async move {
            runtime
                .act(&connector, grants, backend, Arc::default(), "send", &input.to_string())
                .await
                .unwrap()
        }
    };

    let body = "Dear Samira,\n\nYes, Friday works. Café at 10?\n.\n.. two dots, and a lone dot above\n";
    let result = act(serde_json::json!({
        "to": ["samira@example.org"], "cc": ["omar@example.org"], "subject": "Re: Café on Friday?", "body": body, "in_reply_to": "<cafe@example.org>"
    }))
    .await
    .unwrap();
    let result: serde_json::Value = serde_json::from_str(&result).unwrap();

    let sent = s.server.mailbox.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (sent[0].from.as_str(), &sent[0].to),
        (USER, &vec!["samira@example.org".to_string(), "omar@example.org".to_string()])
    );
    // Read it back the way a recipient's mail program would.
    let parsed = mail_parser::MessageParser::default().parse(sent[0].data.as_bytes()).unwrap();
    assert_eq!(parsed.subject(), Some("Re: Café on Friday?"));
    assert_eq!(parsed.body_text(0).unwrap().replace("\r\n", "\n").trim_end(), body.trim_end());
    assert_eq!(parsed.from().unwrap().first().unwrap().name(), Some("Noor"));
    assert_eq!(
        parsed.in_reply_to().unwrap().iter().next().map(|t| t.to_string()).as_deref(),
        Some("cafe@example.org")
    );
    assert_eq!(parsed.message_id(), result["message_id"].as_str());
    assert!(parsed.date().is_some());

    // Refusals come back as words, and nothing more is sent.
    assert_eq!(
        act(serde_json::json!({"to": ["not an address"], "subject": "x", "body": "y"})).await,
        Err("not an address is not an email address".into())
    );
    assert_eq!(
        act(serde_json::json!({"to": [], "subject": "x", "body": "y"})).await,
        Err("a message needs someone to go to".into())
    );
    let refused = act(serde_json::json!({"to": ["nobody@example.org"], "subject": "x", "body": "y"}))
        .await
        .unwrap_err();
    assert!(refused.contains("refused the recipient nobody@example.org: 550"), "{refused}");
    assert_eq!(s.server.mailbox.sent.lock().unwrap().len(), 1);

    // A wrong password: the error names the step, never the password.
    let wrong = backend_with_password(&s.server, "nope-secret");
    let refused = s
        .runtime
        .act(
            &s.connector,
            grants(&s.server),
            wrong,
            Arc::default(),
            "send",
            r#"{"to":["samira@example.org"],"subject":"x","body":"y"}"#,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        refused.contains("refused the sign-in") && !refused.contains("nope") && !refused.contains("bm9wZS"),
        "{refused}"
    );
}

fn backend_with_password(server: &MailServer, password: &str) -> Arc<MemoryBackend> {
    backend(server, &[("password", password)])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connector_reaches_only_what_it_was_granted() {
    let s = setup().await;

    // Another host, or another port on the same host.
    let mut elsewhere = grants(&s.server);
    elsewhere.hosts = vec!["127.0.0.1:1".into(), "example.org:993".into()];
    let result = s
        .runtime
        .run(&s.connector, elsewhere, backend(&s.server, &[("rounds", "1")]), Arc::default())
        .await
        .unwrap();
    assert_eq!(result, Err(format!("this connector is not allowed to reach 127.0.0.1:{}", s.server.imap_port)));
    assert!(s.server.mailbox.heard.lock().unwrap().is_empty(), "nothing was sent");

    // A type it may not write.
    let mut no_write = grants(&s.server);
    no_write.writes = vec!["note".into()];
    let backend2 = backend(&s.server, &[("rounds", "1")]);
    let result = s.runtime.run(&s.connector, no_write, backend2.clone(), Arc::default()).await.unwrap();
    assert_eq!(result, Err("this connector is not allowed to write email items".into()));
    assert!(backend2.items.lock().unwrap().is_empty());

    // A wrong password comes back as words, without the password in them.
    let result = s
        .runtime
        .run(&s.connector, grants(&s.server), backend_with_password(&s.server, "nope-secret"), Arc::default())
        .await
        .unwrap();
    let text = result.unwrap_err();
    assert!(text.contains("refused LOGIN") && !text.contains("nope-secret"), "{text}");
}

/// A message with two files attached, of these sizes in bytes.
fn attached(first: usize, second: usize) -> String {
    use base64::Engine;
    let b64 = |size: usize| base64::engine::general_purpose::STANDARD.encode(vec![7u8; size]);
    format!(
        "From: Samira Haddad <samira@example.org>\r\nTo: Noor <noor@example.org>\r\nSubject: Two files\r\n\
         Date: Tue, 01 Dec 2026 10:00:00 +0000\r\nMessage-ID: <two-files@example.org>\r\nMIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"edge\"\r\n\r\n\
         --edge\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBoth are attached.\r\n\
         --edge\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"first.bin\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n\
         --edge\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"second.bin\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n\
         --edge--\r\n",
        b64(first),
        b64(second)
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn attached_files_are_handed_over_within_what_a_connector_may_take() {
    let s = setup().await;
    // Close to the largest message it fetches: one file that fits, one that is too large.
    s.server.mailbox.deliver(&attached(7 << 20, 9 << 20));
    let ask = async |writes: &[&str], input: serde_json::Value| {
        let backend = backend(&s.server, &[]);
        let grants = Grants {
            writes: writes.iter().map(|w| w.to_string()).collect(),
            memory: 64 << 20,
            ..grants(&s.server)
        };
        let answer = s
            .runtime
            .act(&s.connector, grants, backend.clone(), Arc::default(), "attachments", &input.to_string())
            .await
            .unwrap();
        (answer.map(|a| serde_json::from_str::<serde_json::Value>(&a).unwrap()), backend)
    };
    let (answer, backend) = ask(&["email", "file"], serde_json::json!({ "message_id": "two-files@example.org" })).await;
    let answer = answer.unwrap();
    assert_eq!(answer["files"].as_array().unwrap().len(), 1, "{answer}");
    assert_eq!(
        (answer["files"][0]["name"].as_str(), answer["files"][0]["size"].as_u64()),
        (Some("first.bin"), Some(7 << 20))
    );
    assert_eq!(answer["left_out"][0]["name"], "second.bin", "{answer}");
    assert!(answer["left_out"][0]["why"].as_str().unwrap().contains("larger than"), "{answer}");
    {
        let files = backend.files.lock().unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].0 == "first.bin" && files[0].1 == vec![7u8; 7 << 20]);
    }

    // A connector whose manifest does not write files hands none over.
    let (answer, backend) = ask(&["email"], serde_json::json!({ "message_id": "two-files@example.org", "again": true })).await;
    let answer = answer.unwrap();
    assert!(answer["files"].as_array().unwrap().is_empty(), "{answer}");
    assert!(answer["left_out"][0]["why"].as_str().unwrap().contains("not allowed"), "{answer}");
    assert!(backend.files.lock().unwrap().is_empty());

    // A message larger than it fetches is refused whole.
    s.server.mailbox.deliver(&attached(7 << 20, 13 << 20).replace("two-files@", "too-large@"));
    let (answer, _) = ask(&["email", "file"], serde_json::json!({ "message_id": "too-large@example.org" })).await;
    assert!(answer.unwrap_err().contains("messages of up to 25 MB"));
}
