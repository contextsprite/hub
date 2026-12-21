//! A stand-in mail server for tests: one account, IMAP and SMTP without
//! TLS, and only the commands the mail connector uses.

use std::sync::{Arc, Mutex};

use base64::Engine;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;

/// A message handed to the stand-in over SMTP.
#[derive(Clone, Debug)]
pub struct Sent {
    pub from: String,
    pub to: Vec<String>,
    pub data: String,
}

#[derive(Default)]
pub struct Mailbox {
    user: String,
    password: String,
    /// (uid, raw message)
    mails: Mutex<Vec<(u64, String)>>,
    /// Mail that is in no folder the account watches: only in "All Mail",
    /// which holds these and the inbox's, each under a number of its own.
    archived: Mutex<Vec<String>>,
    /// The searches asked of the server, as they were written.
    pub searched: Mutex<Vec<String>>,
    /// The commands heard, without their arguments.
    pub heard: Mutex<Vec<String>>,
    pub sent: Mutex<Vec<Sent>>,
    arrived: Notify,
    /// Notified each time a connection settles into IDLE.
    pub idling: Notify,
}

pub struct MailServer {
    pub imap_port: u16,
    pub smtp_port: u16,
    pub mailbox: Arc<Mailbox>,
}

/// A plain message from Samira.
pub fn message(subject: &str, body: &str) -> String {
    format!(
        "From: Samira Haddad <samira@example.org>\r\nTo: Noor <noor@example.org>\r\nSubject: {subject}\r\nDate: Tue, 01 Dec 2026 10:00:00 +0000\r\nMessage-ID: <{}@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n",
        subject.to_lowercase().replace(' ', "-")
    )
}

impl Mailbox {
    /// Put a message in the inbox and tell whoever is idling.
    pub fn deliver(&self, raw: &str) {
        let mut mails = self.mails.lock().unwrap();
        let uid = mails.last().map(|m| m.0 + 1).unwrap_or(1);
        mails.push((uid, raw.to_string()));
        drop(mails);
        self.arrived.notify_one();
    }

    /// Put a message where only a search of all mail finds it.
    pub fn archive(&self, raw: &str) {
        self.archived.lock().unwrap().push(raw.to_string());
    }

    /// Stir an idling connection without anything new.
    pub fn stir(&self) {
        self.arrived.notify_one();
    }

    pub fn heard(&self, verb: &str) -> bool {
        self.heard.lock().unwrap().iter().any(|v| v == verb)
    }
}

impl MailServer {
    pub async fn start(user: &str, password: &str, mails: &[String]) -> MailServer {
        let mailbox = Arc::new(Mailbox {
            user: user.into(),
            password: password.into(),
            ..Default::default()
        });
        mailbox
            .mails
            .lock()
            .unwrap()
            .extend(mails.iter().enumerate().map(|(i, m)| (i as u64 + 1, m.clone())));
        let imap = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = MailServer {
            imap_port: imap.local_addr().unwrap().port(),
            smtp_port: smtp.local_addr().unwrap().port(),
            mailbox: mailbox.clone(),
        };
        tokio::spawn(serve_imap(imap, mailbox.clone()));
        tokio::spawn(serve_smtp(smtp, mailbox));
        server
    }
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

async fn serve_imap(listener: TcpListener, mailbox: Arc<Mailbox>) {
    loop {
        let Ok((socket, _)) = listener.accept().await else { return };
        let mailbox = mailbox.clone();
        tokio::spawn(async move {
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"* OK stand-in ready\r\n").await.ok();
            // Which folder is open: the inbox, or all mail.
            let mut all = false;
            while let Ok(Some(line)) = lines.next_line().await {
                let (tag, rest) = line.split_once(' ').unwrap_or((&line, ""));
                let verb = rest.split(' ').next().unwrap_or("").to_string();
                mailbox.heard.lock().unwrap().push(verb.clone());
                if verb == "EXAMINE" || verb == "SELECT" {
                    all = rest.contains("All Mail");
                }
                let mut mails = mailbox.mails.lock().unwrap().clone();
                if all {
                    // The archived first, as the older, then the inbox's.
                    let both: Vec<String> = mailbox.archived.lock().unwrap().iter().cloned().chain(mails.into_iter().map(|m| m.1)).collect();
                    mails = both.into_iter().enumerate().map(|(i, m)| (i as u64 + 101, m)).collect();
                }
                let answer: Vec<u8> = match verb.as_str() {
                    "LOGIN" if rest == format!("LOGIN {} {}", quoted(&mailbox.user), quoted(&mailbox.password)) => format!("{tag} OK hello\r\n").into(),
                    "LOGIN" => format!("{tag} NO wrong name or password\r\n").into(),
                    "EXAMINE" | "SELECT" => format!(
                        "* {} EXISTS\r\n* OK [UIDVALIDITY {}] fine\r\n{tag} OK done\r\n",
                        mails.len(),
                        if all { 9 } else { 7 }
                    )
                    .into(),
                    "LIST" => {
                        format!("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren \\All) \"/\" \"[Mail]/All Mail\"\r\n{tag} OK listed\r\n")
                            .into()
                    }
                    "UID" if rest.starts_with("UID SEARCH UID ") => {
                        let from: u64 = rest[15..].split(':').next().and_then(|n| n.parse().ok()).unwrap_or(1);
                        // Like a real server, `n:*` always includes the last message.
                        let last = mails.last().map(|m| m.0).unwrap_or(0);
                        let uids: Vec<String> = mails.iter().filter(|m| m.0 >= from || m.0 == last).map(|m| m.0.to_string()).collect();
                        format!("* SEARCH {}\r\n{tag} OK searched\r\n", uids.join(" ")).into()
                    }
                    // Words to find: every quoted one must be somewhere in the message. Days are not looked at.
                    "UID" if rest.starts_with("UID SEARCH ") => {
                        mailbox.searched.lock().unwrap().push(rest[11..].to_string());
                        let words: Vec<String> = rest.split('"').skip(1).step_by(2).map(str::to_lowercase).collect();
                        let uids: Vec<String> = mails
                            .iter()
                            .filter(|m| words.iter().all(|w| m.1.to_lowercase().contains(w)))
                            .map(|m| m.0.to_string())
                            .collect();
                        format!("* SEARCH {}\r\n{tag} OK searched\r\n", uids.join(" ")).into()
                    }
                    "UID" if rest.starts_with("UID FETCH ") => {
                        let mut parts = rest[10..].split(' ');
                        let set: Vec<u64> = parts.next().unwrap_or("").split(',').filter_map(|n| n.parse().ok()).collect();
                        let limit: usize = rest
                            .rsplit_once("<0.")
                            .and_then(|(_, r)| r.split('>').next())
                            .and_then(|n| n.parse().ok())
                            .unwrap_or(usize::MAX);
                        let mut out = Vec::new();
                        // Only the head: the header lines, then the start of the text, each a literal of its own.
                        let heads = rest.contains("HEADER.FIELDS");
                        for (seq, (uid, raw)) in mails.iter().enumerate().filter(|(_, m)| heads && set.contains(&m.0)) {
                            let (lines, text) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
                            let lines = format!("{lines}\r\n\r\n");
                            let text = &text.as_bytes()[..text.len().min(limit)];
                            out.extend(
                                format!(
                                    "* {} FETCH (UID {uid} RFC822.SIZE {} FLAGS (\\Seen) BODY[HEADER.FIELDS (FROM SUBJECT)] {{{}}}\r\n{lines} BODY[TEXT]<0> {{{}}}\r\n",
                                    seq + 1,
                                    raw.len(),
                                    lines.len(),
                                    text.len()
                                )
                                .into_bytes(),
                            );
                            out.extend_from_slice(text);
                            out.extend(b")\r\n");
                        }
                        for (seq, (uid, raw)) in mails.iter().enumerate().filter(|(_, m)| !heads && set.contains(&m.0)) {
                            // Asked only how large it is.
                            if !rest.contains("BODY") {
                                out.extend(format!("* {} FETCH (UID {uid} RFC822.SIZE {})\r\n", seq + 1, raw.len()).into_bytes());
                                continue;
                            }
                            let part = &raw.as_bytes()[..raw.len().min(limit)];
                            out.extend(
                                format!(
                                    "* {} FETCH (UID {uid} RFC822.SIZE {} FLAGS () BODY[]<0> {{{}}}\r\n",
                                    seq + 1,
                                    raw.len(),
                                    part.len()
                                )
                                .into_bytes(),
                            );
                            out.extend_from_slice(part);
                            out.extend(b")\r\n");
                        }
                        out.extend(format!("{tag} OK fetched\r\n").into_bytes());
                        out
                    }
                    "IDLE" => {
                        write.write_all(b"+ idling\r\n").await.ok();
                        mailbox.idling.notify_one();
                        tokio::select! {
                            _ = mailbox.arrived.notified() => {
                                let count = mailbox.mails.lock().unwrap().len();
                                write.write_all(format!("* {count} EXISTS\r\n").as_bytes()).await.ok();
                                let done = lines.next_line().await.ok().flatten().unwrap_or_default();
                                assert_eq!(done, "DONE");
                            }
                            done = lines.next_line() => {
                                if done.ok().flatten().as_deref() != Some("DONE") {
                                    return;
                                }
                                mailbox.heard.lock().unwrap().push("DONE unasked".into());
                            }
                        }
                        format!("{tag} OK idle over\r\n").into()
                    }
                    "LOGOUT" => format!("* BYE\r\n{tag} OK bye\r\n").into(),
                    _ => format!("{tag} BAD what\r\n").into(),
                };
                write.write_all(&answer).await.ok();
            }
        });
    }
}

async fn serve_smtp(listener: TcpListener, mailbox: Arc<Mailbox>) {
    loop {
        let Ok((socket, _)) = listener.accept().await else { return };
        let mailbox = mailbox.clone();
        tokio::spawn(async move {
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"220 stand-in ready\r\n").await.ok();
            let (mut signed_in, mut from, mut to) = (false, String::new(), Vec::new());
            let login = base64::engine::general_purpose::STANDARD.encode(format!("\0{}\0{}", mailbox.user, mailbox.password));
            while let Ok(Some(line)) = lines.next_line().await {
                let upper = line.to_uppercase();
                let between = |l: &str| {
                    l.split_once('<')
                        .and_then(|(_, r)| r.split_once('>'))
                        .map(|(a, _)| a.to_string())
                        .unwrap_or_default()
                };
                let answer = if upper.starts_with("EHLO") {
                    "250-stand-in\r\n250 AUTH PLAIN\r\n".to_string()
                } else if upper.starts_with("AUTH PLAIN ") {
                    signed_in = line[11..] == login;
                    if signed_in {
                        "235 welcome\r\n".into()
                    } else {
                        "535 wrong name or password\r\n".into()
                    }
                } else if !signed_in && !upper.starts_with("QUIT") {
                    "530 sign in first\r\n".into()
                } else if upper.starts_with("MAIL FROM:") {
                    from = between(&line);
                    "250 ok\r\n".into()
                } else if upper.starts_with("RCPT TO:") {
                    let address = between(&line);
                    if address.starts_with("nobody@") {
                        "550 no such person here\r\n".into()
                    } else {
                        to.push(address);
                        "250 ok\r\n".into()
                    }
                } else if upper == "DATA" {
                    write.write_all(b"354 go on\r\n").await.ok();
                    let mut data = String::new();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line == "." {
                            break;
                        }
                        data.push_str(line.strip_prefix('.').unwrap_or(&line));
                        data.push_str("\r\n");
                    }
                    mailbox.sent.lock().unwrap().push(Sent {
                        from: from.clone(),
                        to: std::mem::take(&mut to),
                        data,
                    });
                    "250 taken\r\n".into()
                } else if upper.starts_with("QUIT") {
                    write.write_all(b"221 bye\r\n").await.ok();
                    return;
                } else {
                    "500 what\r\n".into()
                };
                write.write_all(answer.as_bytes()).await.ok();
            }
        });
    }
}
