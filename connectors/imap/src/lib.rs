//! Mail over IMAP, as a connector. It signs in with an app password, brings
//! in the headers of messages it has not seen, then holds the connection
//! open with IDLE so new mail arrives as it lands.

mod imap;

wit_bindgen::generate!({ path: "../../wit", world: "connector" });

use sprite::host::log::{self, Level};
use sprite::host::{connection, items, secrets, state};

struct Connector;

export!(Connector);

impl Guest for Connector {
    async fn run() -> Result<(), String> {
        let need = |name: &str| secrets::get(name).ok_or(format!("the {name} setting is missing"));
        let (host, user, password) = (need("host")?, need("user")?, need("password")?);
        let port = secrets::get("port").and_then(|p| p.parse().ok()).unwrap_or(993);
        let folder = secrets::get("folder").unwrap_or("INBOX".into());
        // How long one IDLE may last. Servers drop a silent connection
        // after about half an hour.
        let idle_secs = secrets::get("idle_secs").and_then(|p| p.parse().ok()).unwrap_or(25 * 60);
        // 0 means: keep going until the connection drops.
        let rounds: u64 = secrets::get("rounds").and_then(|p| p.parse().ok()).unwrap_or(0);

        let (tx, rx) = wit_stream::new();
        let incoming = connection::open(host, port, rx).await?;
        let mut session = imap::Session::new(incoming, tx);

        session.greeting().await?;
        session.login(&user, &password).await?;
        let validity = session.select(&folder).await?;

        // A mailbox that was rebuilt numbers its messages afresh.
        if state::get("uidvalidity").as_deref() != Some(validity.as_str()) {
            state::set("uidvalidity", &validity);
            state::set("seen_uid", "0");
        }

        let mut round = 0;
        loop {
            let seen: u64 = state::get("seen_uid").and_then(|s| s.parse().ok()).unwrap_or(0);
            let mails = session.fetch_after(seen).await?;
            if let Some(last) = mails.iter().map(|m| m.uid).max() {
                let batch: Vec<items::Item> = mails
                    .iter()
                    .map(|m| items::Item {
                        id: format!("{validity}-{}", m.uid),
                        json: m.json(&folder),
                    })
                    .collect();
                let count = batch.len();
                items::put("email".into(), batch).await?;
                state::set("seen_uid", &last.to_string());
                log::write(Level::Info, &format!("{count} new in {folder}"));
            }
            round += 1;
            if rounds != 0 && round >= rounds {
                break;
            }
            session.idle(idle_secs).await?;
        }
        session.logout().await;
        Ok(())
    }
}
