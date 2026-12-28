//! Mail through a connector (build plan, slice 3): a person connects a mail
//! account, the connector runs as a WebAssembly component and brings mail
//! in, an agent finds an email once mail is shared with it, a message the
//! agent writes is sent only after the person approves it, and removing
//! the source changes nothing else.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::time::Duration;

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;
use sprite_wasm::standin::{MailServer, message};

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const USER: &str = "noor@example.org";
const PASSWORD: &str = "app-password-for-tests";

/// A folder laid out like the image's /usr/lib/sprite/connectors.
fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join("mail.wasm"), dir.join("mail.wasm")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    std::fs::copy(from.join("mail.json"), dir.join("mail.json")).unwrap();
    dir.to_str().unwrap().to_string()
}

/// Ask until the answer satisfies `done`, for up to 30 seconds.
async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..300 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 30 seconds for {what}");
}

fn grants(email: Option<&str>) -> Value {
    let mut grants: Vec<Value> = ["note", "task", "list_item"].iter().map(|t| json!({ "type": t, "access": "write" })).collect();
    if let Some(access) = email {
        grants.push(json!({ "type": "email", "access": access }));
    }
    json!({ "grants": grants })
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_is_connected_found_sent_with_approval_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let server = MailServer::start(USER, PASSWORD, &[message("First", "Hello there."), message("Second", "The boiler is fixed.")]).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();

    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let note = agent
        .call("save", json!({ "type": "note", "title": "Plumber", "text": "Call about the boiler" }))
        .await;

    // ---- before anything is connected ----
    let list: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert_eq!(list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["health", "mail"]);
    assert!(phone.get::<Vec<SourceInfo>>("/v1/sources").await.is_empty());
    assert!(
        agent.call("sources", json!({})).await["note"]
            .as_str()
            .unwrap()
            .contains("No source is connected")
    );
    assert!(agent.refused("search", json!({ "types": ["email"] })).await.contains("no `email` here"));

    // ---- the person connects their mail ----
    // No list of the year's mail here: this account keeps only what it brings in whole.
    let settings = json!({ "user": USER, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor", "list_days": "0" });
    let (code, body) = phone
        .send("POST", "/v1/sources", Some(json!({ "connector": "mail", "settings": settings })))
        .await;
    assert_eq!((code, body["error"].as_str().unwrap_or("")), (400, "App password is needed"));
    let mut with_password = settings.clone();
    with_password["password"] = json!(PASSWORD);
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "mail", "settings": with_password })).await;
    assert_eq!((source.name.as_str(), source.state.as_str()), (USER, "starting"));
    assert!(!source.settings.contains_key("password"), "a secret setting is never sent back");
    let (code, _) = phone
        .send("POST", "/v1/sources", Some(json!({ "connector": "mail", "settings": with_password })))
        .await;
    assert_eq!(code, 400, "the same account is not connected twice");

    let sources = until(
        "the mail to land",
        async || phone.get::<Vec<SourceInfo>>("/v1/sources").await,
        |s| s[0].items == 2,
    )
    .await;
    assert_eq!((sources[0].state.as_str(), sources[0].error.as_str()), ("working", ""));
    let detail: SourceInfo = phone.get(&format!("/v1/sources/{}", source.id)).await;
    assert!(detail.log.iter().any(|l| l.text == "2 new in INBOX"), "{:?}", detail.log);

    // ---- an assistant sees mail only once the person shares it ----
    let schema = agent.call("schema", json!({})).await;
    assert!(
        schema["types"].as_array().unwrap().iter().all(|t| t["type"] != "email"),
        "connecting mail shares it with nobody"
    );
    assert!(agent.refused("search", json!({ "types": ["email"] })).await.contains("no `email` here"));
    assert!(
        agent
            .refused("send_email", json!({ "to": ["samira@example.org"], "subject": "x", "body": "y" }))
            .await
            .contains("has not let you")
    );

    let (code, _) = phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants(Some("read")))).await;
    assert_eq!(code, 200);
    let schema = agent.call("schema", json!({})).await;
    let email = schema["types"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["type"] == "email")
        .expect("email is listed now");
    assert_eq!((email["count"].as_u64(), email["access"].as_str()), (Some(2), Some("read")));
    assert_eq!(agent.call("sources", json!({})).await["sources"][0]["state"], "working");

    // "Claude finds an email": a word from the body, next to a note with the same word.
    let found = agent.call("search", json!({ "query": "boiler" })).await;
    let kinds: Vec<&str> = found["results"].as_array().unwrap().iter().map(|r| r["type"].as_str().unwrap()).collect();
    assert_eq!(kinds.len(), 2);
    assert!(kinds.contains(&"email") && kinds.contains(&"note"));
    let hit = agent.call("search", json!({ "query": "samira boiler", "types": ["email"] })).await["results"][0].clone();
    assert_eq!(hit["title"], "Second");
    let mail = agent.call("get", json!({ "id": hit["id"] })).await;
    assert_eq!(
        (mail["type"].as_str(), mail["text"].as_str(), mail["from"][0]["address"].as_str()),
        (Some("email"), Some("The boiler is fixed."), Some("samira@example.org"))
    );
    assert_eq!(mail["at"], "2026-12-01T10:00:00Z");
    assert!(
        agent.call("search", json!({ "types": ["email"], "since": "2026-12-02" })).await["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // New mail arrives on the open connection, with nobody asking.
    server.mailbox.deliver(&message("Invoice for the boiler", "It comes to 120 euros."));
    until(
        "new mail to be found",
        async || agent.call("search", json!({ "query": "euros" })).await,
        |r| r["results"].as_array().is_some_and(|a| a.len() == 1),
    )
    .await;

    // ---- sending waits for the person ----
    assert!(
        agent
            .refused("send_email", json!({ "to": ["samira@example.org"], "subject": "x", "body": "y" }))
            .await
            .contains("has not let you"),
        "reading is not sending"
    );
    phone
        .send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants(Some("write"))))
        .await;
    let draft = json!({ "to": ["samira@example.org"], "subject": "Re: Second", "body": "Thank you, Samira.\n\nNoor", "in_reply_to": mail["message_id"] });
    let asked = agent.call("send_email", draft.clone()).await;
    assert_eq!(asked["state"], "waiting");
    let request = asked["request_id"].as_str().unwrap().to_string();
    assert_eq!(agent.call("request_status", json!({ "id": request })).await["state"], "waiting");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(server.mailbox.sent.lock().unwrap().is_empty(), "asking sends nothing");

    let waiting: Vec<ApprovalInfo> = phone.get("/v1/approvals").await;
    assert_eq!(waiting.len(), 1);
    assert_eq!(
        (
            waiting[0].state.as_str(),
            waiting[0].asked_by.as_str(),
            waiting[0].action.as_str(),
            waiting[0].source_name.as_str()
        ),
        ("waiting", "claude", "send", USER)
    );
    assert_eq!(waiting[0].input, draft, "the person sees exactly what would be sent");

    let answered: ApprovalInfo = phone.post(&format!("/v1/approvals/{request}"), json!({ "approve": true })).await;
    assert!(answered.state == "approved" || answered.state == "done");
    let status = until(
        "the message to go out",
        async || agent.call("request_status", json!({ "id": request })).await,
        |s| s["state"] != "approved",
    )
    .await;
    assert_eq!(status["state"], "done", "{status}");
    let sent = server.mailbox.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, ["samira@example.org"]);
    assert!(
        sent[0].data.contains("Subject: Re: Second") && sent[0].data.contains("In-Reply-To: <second@example.org>"),
        "{}",
        sent[0].data
    );
    assert_eq!(
        phone
            .send("POST", &format!("/v1/approvals/{request}"), Some(json!({ "approve": true })))
            .await
            .0,
        409,
        "an answer is taken once"
    );

    // Declined: nothing goes out, and the assistant is told.
    let second = agent
        .call("send_email", json!({ "to": ["omar@example.org"], "subject": "Hello", "body": "Hi Omar" }))
        .await["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let declined: ApprovalInfo = phone.post(&format!("/v1/approvals/{second}"), json!({ "approve": false })).await;
    assert_eq!(declined.state, "declined");
    assert_eq!(agent.call("request_status", json!({ "id": second })).await["state"], "declined");
    assert_eq!(server.mailbox.sent.lock().unwrap().len(), 1);

    // ---- locked: the connector stops; unlocked: it catches up ----
    let _: Locked = phone.post("/v1/lock", json!({})).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    server.mailbox.deliver(&message("While you were out", "Arrived while the box was locked."));
    let _: Locked = phone
        .post(
            "/v1/unlock",
            UnlockRequest {
                data_key: phone.data_key.clone(),
                household_key: Some(phone.household_key.clone()),
            },
        )
        .await;
    until(
        "mail from the locked time",
        async || phone.get::<Vec<SourceInfo>>("/v1/sources").await,
        |s| s[0].items == 4,
    )
    .await;

    // ---- pausing, and removing: nothing else changes ----
    let paused: SourceInfo = phone.post(&format!("/v1/sources/{}", source.id), json!({ "paused": true })).await;
    assert_eq!(paused.state, "paused");
    tokio::time::sleep(Duration::from_millis(300)).await;
    server.mailbox.deliver(&message("Paused", "Not brought in while paused."));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(phone.get::<Vec<SourceInfo>>("/v1/sources").await[0].items, 4);

    let (code, _) = phone.send("DELETE", &format!("/v1/sources/{}", source.id), Some(json!({}))).await;
    assert_eq!(code, 200);
    assert!(phone.get::<Vec<SourceInfo>>("/v1/sources").await.is_empty());
    assert!(
        agent.call("search", json!({ "query": "boiler", "types": ["email"] })).await["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        agent.call("get", json!({ "id": note["id"] })).await["title"],
        "Plumber",
        "the person's own notes are untouched"
    );
    assert!(agent.refused("get", json!({ "id": hit["id"] })).await.contains("no item"));
    assert!(
        agent
            .refused("send_email", json!({ "to": ["samira@example.org"], "subject": "x", "body": "y" }))
            .await
            .contains("no mail account")
    );

    // Nothing of the mail is readable on disk.
    for entry in walk(&dir.path().join("data")) {
        let bytes = std::fs::read(&entry).unwrap();
        for needle in ["boiler", PASSWORD, "samira@example.org"] {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "{needle} is readable in {}",
                entry.display()
            );
        }
    }
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        // What holds data is folders and files; the console's socket holds none.
        if path.is_dir() {
            out.extend(walk(&path))
        } else if path.is_file() {
            out.push(path)
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn older_and_archived_mail_is_found_on_the_server_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let server = MailServer::start(USER, PASSWORD, &[message("First", "Hello there.")]).await;
    // Mail the box never brought in: it is in no folder the account watches.
    server.mailbox.archive(&message("Dentist invoice", "Your invoice for the treatment in March."));
    server.mailbox.archive(&message("Newsletter", "Nothing of note."));
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = ["email", "found_email", "mail_index", "plugin:mail"]
        .iter()
        .map(|kind| Grant {
            kind: kind.to_string(),
            access: "read".into(),
        })
        .collect();
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "claude".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let source: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "mail", "settings": { "user": USER, "password": PASSWORD, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor" } }),
        )
        .await;
    until(
        "the inbox",
        async || phone.get::<SourceInfo>(&format!("/v1/sources/{}", source.id)).await,
        |s| s.items >= 1,
    )
    .await;
    let count = async |table: &str| agent.call("query", json!({ "sql": format!("SELECT count(*) FROM {table}") })).await["rows"][0][0].clone();
    assert_eq!(count("email").await, json!(1));

    // A list of all mail of the past year, archived or not: who, what, when and the first lines, not the whole.
    until("the list of mail", async || count("mail_index").await, |n| *n == json!(3)).await;
    let listed = agent
        .call(
            "query",
            json!({ "sql": "SELECT title, start, folder, message_id FROM mail_index ORDER BY title" }),
        )
        .await["rows"]
        .clone();
    assert_eq!(
        listed,
        json!([
            [
                "Dentist invoice",
                "Your invoice for the treatment in March.",
                "[Mail]/All Mail",
                "dentist-invoice@example.org"
            ],
            ["First", "Hello there.", "[Mail]/All Mail", "first@example.org"],
            ["Newsletter", "Nothing of note.", "[Mail]/All Mail", "newsletter@example.org"],
        ])
    );
    assert_eq!(count("email").await, json!(1));
    // The whole of one the list names is brought in by its id.
    let whole = agent.call("mail_search", json!({ "message_id": "newsletter@example.org" })).await;
    assert_eq!(
        (whole["matches"].as_u64(), whole["messages"][0]["subject"].as_str()),
        (Some(1), Some("Newsletter")),
        "{whole}"
    );
    assert_eq!(
        server.mailbox.searched.lock().unwrap().last().unwrap(),
        "HEADER MESSAGE-ID \"<newsletter@example.org>\""
    );
    server.mailbox.searched.lock().unwrap().clear();

    // Asked of the server, in all mail, between days: found, and kept apart from the inbox's.
    let found = agent.call("mail_search", json!({ "text": "invoice", "since": "2026-01-01" })).await;
    assert_eq!(
        (found["matches"].as_u64(), found["folder"].as_str()),
        (Some(1), Some("[Mail]/All Mail")),
        "{found}"
    );
    assert_eq!(found["messages"][0]["subject"], "Dentist invoice");
    assert!(found["messages"][0]["start"].as_str().unwrap().contains("treatment in March"), "{found}");
    assert!(found["remembered"].is_null());
    assert_eq!(server.mailbox.searched.lock().unwrap().clone(), ["TEXT \"invoice\" SINCE 1-Jan-2026"]);
    let kept = agent
        .call("query", json!({ "sql": "SELECT title, folder FROM found_email ORDER BY title DESC" }))
        .await["rows"]
        .clone();
    assert_eq!(kept, json!([["Newsletter", "[Mail]/All Mail"], ["Dentist invoice", "[Mail]/All Mail"]]));
    assert_eq!(count("email").await, json!(1));

    // The same search again is answered from memory; asked to, it goes to the server again.
    let again = agent.call("mail_search", json!({ "text": "invoice", "since": "2026-01-01" })).await;
    assert_eq!(
        (again["remembered"].as_bool(), again["messages"][0]["subject"].as_str()),
        (Some(true), Some("Dentist invoice"))
    );
    assert_eq!(server.mailbox.searched.lock().unwrap().len(), 1);
    agent
        .call("mail_search", json!({ "text": "invoice", "since": "2026-01-01", "again": true }))
        .await;
    assert_eq!(server.mailbox.searched.lock().unwrap().len(), 2);
    assert_eq!(count("found_email").await, json!(2));

    // Many matches come a page at a time, newest first, and each page says where the next starts.
    for n in 1..=5 {
        server.mailbox.archive(&message(&format!("Statement {n}"), "Your monthly statement."));
    }
    let subjects = |page: &Value| {
        page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["subject"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let first = agent.call("mail_search", json!({ "subject": "statement", "limit": 2 })).await;
    assert_eq!(subjects(&first), ["Statement 5", "Statement 4"]);
    assert_eq!(
        (first["matches"].as_u64(), first["older_left"].as_u64(), first["next_skip"].as_u64()),
        (Some(5), Some(3), Some(2)),
        "{first}"
    );
    let second = agent.call("mail_search", json!({ "subject": "statement", "limit": 2, "skip": 2 })).await;
    assert_eq!(subjects(&second), ["Statement 3", "Statement 2"]);
    assert_eq!(second["next_skip"].as_u64(), Some(4));
    let last = agent.call("mail_search", json!({ "subject": "statement", "limit": 2, "skip": 4 })).await;
    assert_eq!(subjects(&last), ["Statement 1"]);
    assert!(last["next_skip"].is_null() && last["older_left"].is_null(), "{last}");
    // Every page's messages are kept, beside the one found before.
    assert_eq!(count("found_email").await, json!(7));

    // Only the folder the account watches, when asked so; and something to look for is needed.
    let inbox = agent.call("mail_search", json!({ "subject": "first", "inbox_only": true })).await;
    assert_eq!((inbox["matches"].as_u64(), inbox["folder"].as_str()), (Some(1), Some("INBOX")), "{inbox}");
    let said = agent.refused("mail_search", json!({})).await;
    assert!(said.contains("say what to look for"), "{said}");
    let said = agent.refused("mail_search", json!({ "since": "March" })).await;
    assert!(said.contains("not a day"), "{said}");
}

/// A message with a statement and a note attached, and a logo shown in its text.
fn with_attachments() -> String {
    let csv = "date,description,amount\n2026-10-03,Shop,12.50\n2026-10-04,Cafe,3.00\n2026-10-09,Bar,4.50\n";
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 40]].concat();
    format!(
        "From: Samira Haddad <samira@example.org>\r\nTo: Noor <noor@example.org>\r\nSubject: Your statement\r\n\
         Date: Tue, 01 Dec 2026 10:00:00 +0000\r\nMessage-ID: <statement@example.org>\r\nMIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"edge\"\r\n\r\n\
         --edge\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nThe statement for October is attached.\r\n\
         --edge\r\nContent-Type: text/csv; name=\"october.csv\"\r\nContent-Disposition: attachment; filename=\"october.csv\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n\
         --edge\r\nContent-Type: image/png\r\nContent-Disposition: inline\r\nContent-ID: <logo>\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n\
         --edge\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Disposition: attachment; filename=\"../notes.txt\"\r\n\r\n\
         The meter is read on 3 November.\r\n\
         --edge--\r\n",
        b64(csv.as_bytes()),
        b64(&png)
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_attached_to_a_message_is_brought_onto_the_box_and_read_there() {
    let dir = tempfile::tempdir().unwrap();
    let server = MailServer::start(USER, PASSWORD, &[message("First", "Hello there."), with_attachments()]).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = ["email", "plugin:mail"]
        .iter()
        .map(|kind| Grant {
            kind: kind.to_string(),
            access: "read".into(),
        })
        .collect();
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "claude".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let source: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "mail", "settings": { "user": USER, "password": PASSWORD, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor", "list_days": "0" } }),
        )
        .await;
    until(
        "the inbox",
        async || phone.get::<SourceInfo>(&format!("/v1/sources/{}", source.id)).await,
        |s| s.items >= 2,
    )
    .await;

    // The email says what is attached; the files themselves are still with the mail server.
    let named = agent
        .call(
            "query",
            json!({ "sql": "SELECT attachment_names FROM email WHERE message_id = 'statement@example.org'" }),
        )
        .await["rows"][0][0]
        .clone();
    assert_eq!(named, json!("october.csv, ../notes.txt"));

    // Asked for, they are fetched and the box reads them as it reads a file handed over.
    let attached = agent.call("mail_attachments", json!({ "message_id": "<statement@example.org>" })).await;
    let files = attached["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{attached}");
    assert_eq!(
        (files[0]["name"].as_str(), files[0]["kind"].as_str()),
        (Some("october.csv"), Some("CSV")),
        "{attached}"
    );
    assert!(files[0]["about"].as_str().unwrap().contains("3 lines with a date and an amount"), "{attached}");
    assert_eq!(files[1]["kind"], "text", "{attached}");
    assert!(attached["left_out"].is_null(), "{attached}");
    // The box keeps them under their names alone, as they were sent.
    let kept: FileDown = phone.get(&format!("/v1/files/{}", files[0]["file"].as_str().unwrap())).await;
    assert_eq!(kept.name, "october.csv");
    assert!(
        String::from_utf8(unb64(&kept.data).unwrap())
            .unwrap()
            .starts_with("date,description,amount\n2026-10-03,Shop,12.50")
    );
    let kept: FileDown = phone.get(&format!("/v1/files/{}", files[1]["file"].as_str().unwrap())).await;
    assert_eq!(kept.name, "notes.txt");
    assert_eq!(
        String::from_utf8(unb64(&kept.data).unwrap()).unwrap().trim(),
        "The meter is read on 3 November."
    );

    // Asked again, the same files are named and nothing is fetched twice.
    let asked = server.mailbox.searched.lock().unwrap().len();
    let again = agent.call("mail_attachments", json!({ "message_id": "statement@example.org" })).await;
    assert_eq!((again["remembered"].as_bool(), &again["files"]), (Some(true), &attached["files"]), "{again}");
    assert_eq!(server.mailbox.searched.lock().unwrap().len(), asked);

    // A message with nothing attached says so; one the server does not have is refused.
    let none = agent.call("mail_attachments", json!({ "message_id": "first@example.org" })).await;
    assert!(
        none["files"].as_array().unwrap().is_empty() && none["note"].as_str().unwrap().contains("Nothing is attached"),
        "{none}"
    );
    let said = agent.refused("mail_attachments", json!({ "message_id": "nobody@example.org" })).await;
    assert!(said.contains("no message with that"), "{said}");
}
