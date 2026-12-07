//! Just enough IMAP4rev1: LOGIN, SELECT, UID FETCH of headers, IDLE.

use futures::future::{Either, select};
use wit_bindgen::{StreamReader, StreamResult, StreamWriter};

pub struct Session {
    lines: Lines,
    tx: StreamWriter<u8>,
    tag: u32,
}

pub struct Mail {
    pub uid: u64,
    pub size: u64,
    pub received: String,
    pub headers: Vec<(String, String)>,
}

impl Mail {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }

    pub fn json(&self, folder: &str) -> String {
        let field = |k: &str, v: &str| format!("\"{k}\":\"{}\"", escape(v));
        format!(
            "{{{},{},{},{},{},{},{},\"size\":{}}}",
            field("subject", self.header("subject")),
            field("from", self.header("from")),
            field("to", self.header("to")),
            field("date", self.header("date")),
            field("message_id", self.header("message-id")),
            field("received", &self.received),
            field("folder", folder),
            self.size
        )
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// A quoted IMAP string.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Session {
    pub fn new(rx: StreamReader<u8>, tx: StreamWriter<u8>) -> Self {
        Session {
            lines: Lines {
                rx,
                buf: Vec::new(),
                at: 0,
                closed: false,
            },
            tx,
            tag: 0,
        }
    }

    async fn send(&mut self, text: &str) -> Result<(), String> {
        let left = self.tx.write_all(format!("{text}\r\n").into_bytes()).await;
        if left.is_empty() {
            Ok(())
        } else {
            Err("the mail server closed the connection".into())
        }
    }

    /// Send a command; return the untagged lines of its answer.
    async fn command(&mut self, text: &str) -> Result<Vec<Reply>, String> {
        self.tag += 1;
        let tag = format!("s{}", self.tag);
        self.send(&format!("{tag} {text}")).await?;
        let mut replies = Vec::new();
        loop {
            let reply = self.lines.reply().await?;
            if let Some(rest) = reply.line.strip_prefix(&format!("{tag} ")) {
                if rest.starts_with("OK") {
                    return Ok(replies);
                }
                // Never echo the command: it may hold the password.
                let verb = text.split(' ').next().unwrap_or("");
                return Err(format!("the mail server refused {verb}: {rest}"));
            }
            replies.push(reply);
        }
    }

    pub async fn greeting(&mut self) -> Result<(), String> {
        let hello = self.lines.reply().await?;
        if hello.line.starts_with("* OK") || hello.line.starts_with("* PREAUTH") {
            Ok(())
        } else {
            Err(format!("that does not look like a mail server: {}", hello.line))
        }
    }

    pub async fn login(&mut self, user: &str, password: &str) -> Result<(), String> {
        self.command(&format!("LOGIN {} {}", quoted(user), quoted(password))).await.map(|_| ())
    }

    /// Open a folder read-only-in-effect (we only PEEK); returns UIDVALIDITY.
    pub async fn select(&mut self, folder: &str) -> Result<String, String> {
        let replies = self.command(&format!("SELECT {}", quoted(folder))).await?;
        for reply in &replies {
            if let Some(at) = reply.line.find("[UIDVALIDITY ") {
                let rest = &reply.line[at + 13..];
                return Ok(rest.split(']').next().unwrap_or("").to_string());
            }
        }
        Ok("0".into())
    }

    /// Headers of every message with a UID above `seen`.
    pub async fn fetch_after(&mut self, seen: u64) -> Result<Vec<Mail>, String> {
        let ask = format!(
            "UID FETCH {}:* (UID RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE MESSAGE-ID)])",
            seen + 1
        );
        let replies = self.command(&ask).await?;
        let mut mails = Vec::new();
        for reply in replies {
            if !reply.line.contains(" FETCH (") {
                continue;
            }
            let Some(uid) = word_after(&reply.line, "UID ").and_then(|w| w.parse().ok()) else {
                continue;
            };
            // `n:*` always answers with the newest message, even an old one.
            if uid <= seen {
                continue;
            }
            let size = word_after(&reply.line, "RFC822.SIZE ").and_then(|w| w.parse().ok()).unwrap_or(0);
            let received = reply
                .line
                .find("INTERNALDATE \"")
                .map(|at| &reply.line[at + 14..])
                .and_then(|r| r.split('"').next())
                .unwrap_or("")
                .to_string();
            let text = String::from_utf8_lossy(&reply.literal).into_owned();
            mails.push(Mail {
                uid,
                size,
                received,
                headers: headers(&text),
            });
        }
        mails.sort_by_key(|m| m.uid);
        Ok(mails)
    }

    /// Wait in IDLE until the server says something arrived, or `secs` pass.
    pub async fn idle(&mut self, secs: u64) -> Result<(), String> {
        self.tag += 1;
        let tag = format!("s{}", self.tag);
        self.send(&format!("{tag} IDLE")).await?;
        let mut timer = Box::pin(wasip3::clocks::monotonic_clock::wait_for(secs * 1_000_000_000));
        let mut done = false;
        loop {
            let reply = if done {
                self.lines.reply().await?
            } else {
                // The read is never dropped half-way: when the timer wins,
                // the same read goes on after DONE is sent.
                match select(Box::pin(self.lines.reply()), timer.as_mut()).await {
                    Either::Left((reply, _)) => reply?,
                    Either::Right((_, reading)) => {
                        let left = self.tx.write_all(b"DONE\r\n".to_vec()).await;
                        if !left.is_empty() {
                            return Err("the mail server closed the connection".into());
                        }
                        done = true;
                        reading.await?
                    }
                }
            };
            if let Some(rest) = reply.line.strip_prefix(&format!("{tag} ")) {
                return if rest.starts_with("OK") {
                    Ok(())
                } else {
                    Err(format!("the mail server refused IDLE: {rest}"))
                };
            }
            if !done && reply.line.starts_with("* ") && (reply.line.ends_with(" EXISTS") || reply.line.ends_with(" RECENT")) {
                self.send("DONE").await?;
                done = true;
            }
        }
    }

    pub async fn logout(&mut self) {
        let _ = self.command("LOGOUT").await;
    }
}

fn word_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = &line[line.find(key)? + key.len()..];
    Some(rest.split(|c: char| c == ' ' || c == ')').next().unwrap_or(""))
}

/// Unfold a header block into (name, value) pairs.
fn headers(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = out.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            out.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    out
}

/// One line from the server, and the literal (`{n}` bytes) it carried, if
/// any. A line with several literals keeps only the first; the rest of the
/// line is joined on.
pub struct Reply {
    pub line: String,
    pub literal: Vec<u8>,
}

struct Lines {
    rx: StreamReader<u8>,
    buf: Vec<u8>,
    at: usize,
    closed: bool,
}

impl Lines {
    async fn fill(&mut self) -> Result<(), String> {
        if self.closed {
            return Err("the mail server closed the connection".into());
        }
        if self.at > 0 && self.at == self.buf.len() {
            self.buf.clear();
            self.at = 0;
        }
        let (result, chunk) = self.rx.read(Vec::with_capacity(8192)).await;
        self.buf.extend_from_slice(&chunk);
        if matches!(result, StreamResult::Dropped) {
            self.closed = true;
            if chunk.is_empty() {
                return Err("the mail server closed the connection".into());
            }
        }
        // A mailbox is not allowed to fill the connector's memory.
        if self.buf.len() - self.at > 4 * 1024 * 1024 {
            return Err("the mail server sent more than this connector takes at once".into());
        }
        Ok(())
    }

    async fn line(&mut self) -> Result<String, String> {
        loop {
            if let Some(end) = self.buf[self.at..].windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[self.at..self.at + end]).into_owned();
                self.at += end + 2;
                return Ok(line);
            }
            self.fill().await?;
        }
    }

    async fn bytes(&mut self, n: usize) -> Result<Vec<u8>, String> {
        while self.buf.len() - self.at < n {
            self.fill().await?;
        }
        let out = self.buf[self.at..self.at + n].to_vec();
        self.at += n;
        Ok(out)
    }

    async fn reply(&mut self) -> Result<Reply, String> {
        let mut line = self.line().await?;
        let mut literal = Vec::new();
        // `... {123}` at the end of a line: 123 raw bytes follow, then more line.
        while let Some(n) = line
            .strip_suffix('}')
            .and_then(|l| l.rsplit_once('{'))
            .and_then(|(_, n)| n.parse::<usize>().ok())
        {
            let data = self.bytes(n).await?;
            if literal.is_empty() {
                literal = data;
            }
            line.push(' ');
            line.push_str(&self.line().await?);
        }
        Ok(Reply { line, literal })
    }
}
