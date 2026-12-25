//! The box's console: a few commands for whoever sits at the machine the
//! box runs on. They are for a person who has lost a device, or every one.
//!
//! - `sprited devices [PERSON]` lists a person's devices.
//! - `sprited remove-device ID` takes one off as lost.
//! - `sprited join-code [PERSON]` prints a code that lets a new device in.
//!
//! The running box listens on a Unix socket in its data folder, and the
//! commands above talk to it. Nothing here is reachable over the network:
//! the socket is a file, mode 0600, in a folder only the box's account can
//! write to, and a caller is answered only when it runs as that account
//! (or as root). The box does not listen at all when the folder is someone
//! else's or others can write to it.
//!
//! Whoever can run these already has the box's account on its machine, and
//! with it the data folder and, while a person's data is open, the memory
//! their keys are in. The commands give such a caller nothing more.
//!
//! One line of JSON goes in and one comes out, then the box hangs up.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

use crate::hub::Hub;
use crate::iso;

/// The socket's name in the data folder.
pub const SOCKET: &str = "console.sock";

const USAGE: &str = "Run on the box's own machine, as the box's account, while the box runs:
  sprited devices [PERSON]     list a person's devices
  sprited remove-device ID     take a lost device off: it can do nothing more
  sprited join-code [PERSON]   print a code that lets a new device in
  sprited --version            print which sprited this is
  sprited --help               print this
PERSON is a person's id, or their name while their data is open. It may be
left out when the box has one person. Without a command, sprited is the box.";

#[derive(Serialize, Deserialize, Default)]
pub struct Request {
    /// `devices`, `remove-device` or `join-code`.
    pub command: String,
    #[serde(default)]
    pub person: String,
    #[serde(default)]
    pub device: String,
}

#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    /// What to print: the answer, or why there is none.
    pub text: String,
}

pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOCKET)
}

// ---- the box's side ----

/// The socket this box listens on, to take away when it stops.
pub struct Listening {
    pub path: PathBuf,
    file: (u64, u64),
}

impl Listening {
    /// Remove the socket, unless a box started since has put its own there.
    pub fn close(&self) {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.file) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Listen for console commands in the data folder. An error says why the
/// box does not: it then runs without a console.
pub fn listen(hub: Arc<Hub>, data_dir: &Path) -> Result<Listening> {
    let me = unsafe { libc::geteuid() };
    let folder = std::fs::metadata(data_dir).with_context(|| format!("look at {}", data_dir.display()))?;
    if folder.uid() != me {
        bail!("{} belongs to another account", data_dir.display());
    }
    if folder.mode() & 0o022 != 0 {
        bail!("{} can be written to by other accounts (chmod go-w it)", data_dir.display());
    }
    let path = socket_path(data_dir);
    // One left by a box that did not stop cleanly. Nothing listens on it.
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("remove the old {}", path.display())),
        _ => {}
    }
    // The umask set at the start keeps it from others from the moment it is made.
    let listener = std::os::unix::net::UnixListener::bind(&path).with_context(|| format!("listen on {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let made = std::fs::symlink_metadata(&path)?;
    let listening = Listening {
        path,
        file: (made.dev(), made.ino()),
    };
    listener.set_nonblocking(true)?;
    let listener = tokio::net::UnixListener::from_std(listener)?;
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let hub = hub.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(10), serve_one(hub, stream, me)).await;
            });
        }
    });
    Ok(listening)
}

async fn serve_one(hub: Arc<Hub>, stream: tokio::net::UnixStream, me: u32) -> Result<()> {
    // The file's mode already says who may connect; this asks the kernel
    // who did.
    let uid = stream.peer_cred()?.uid();
    let (read, mut write) = stream.into_split();
    let reply = if uid != me && uid != 0 {
        refuse("The console is for the box's own account.")
    } else {
        let mut line = String::new();
        tokio::io::BufReader::new(read.take(4096)).read_line(&mut line).await?;
        match serde_json::from_str::<Request>(&line) {
            Ok(req) => answer(&hub, &req),
            Err(_) => refuse("That is not a console command."),
        }
    };
    let mut out = serde_json::to_vec(&reply)?;
    out.push(b'\n');
    write.write_all(&out).await?;
    write.shutdown().await?;
    Ok(())
}

fn refuse(why: impl Into<String>) -> Reply {
    Reply { ok: false, text: why.into() }
}

fn done(text: impl Into<String>) -> Reply {
    Reply { ok: true, text: text.into() }
}

/// A person's name, readable only while their data is open.
fn name_of(hub: &Hub, person_id: &str) -> String {
    hub.store(person_id).and_then(|store| store.meta("name").ok().flatten()).unwrap_or_default()
}

/// A stored name made safe to print. A device chooses its own name, a
/// waiting one too, so a name is not trusted with the terminal: a line
/// break could start a row that was never a device, and a control or a
/// text-direction mark could hide "waiting" or move the id. Each such
/// character is written out as `\u{..}`, and a backslash is doubled so
/// the written form cannot be faked either.
fn plain(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        let hidden = c.is_control()
            || matches!(c,
                '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}');
        if hidden {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else if c == '\\' {
            out.push_str("\\\\");
        } else {
            out.push(c);
        }
    }
    out
}

/// A person as the console shows them: `Name (id)`, or the id alone.
fn shown(hub: &Hub, person_id: &str) -> String {
    match plain(&name_of(hub, person_id)).as_str() {
        "" => person_id.to_string(),
        name => format!("{name} ({person_id})"),
    }
}

/// Which person is meant: the one named, or the only one.
fn person(hub: &Hub, named: &str) -> std::result::Result<String, String> {
    let people = hub.people();
    let named = named.trim();
    if people.is_empty() {
        return Err("This box is not claimed yet: it has no people.".into());
    }
    let list = || {
        let lines: Vec<String> = people
            .iter()
            .map(|p| {
                let state = if hub.store(p).is_some() { "open" } else { "locked" };
                format!("  {}  ({state})", shown(hub, p))
            })
            .collect();
        lines.join("\n")
    };
    if named.is_empty() {
        return match people.as_slice() {
            [only] => Ok(only.clone()),
            _ => Err(format!("This box has several people. Say which one, by id:\n{}", list())),
        };
    }
    if let Some(found) = people.iter().find(|p| p.as_str() == named) {
        return Ok(found.clone());
    }
    let by_name: Vec<&String> = people.iter().filter(|p| name_of(hub, p).eq_ignore_ascii_case(named)).collect();
    match by_name.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(format!(
            "Nobody here is called that. A person whose data is locked goes by id only:\n{}",
            list()
        )),
        _ => Err(format!("More than one person here is called that. Say which one, by id:\n{}", list())),
    }
}

fn answer(hub: &Hub, req: &Request) -> Reply {
    match req.command.as_str() {
        "devices" => match person(hub, &req.person) {
            Ok(person_id) => done(devices(hub, &person_id)),
            Err(why) => refuse(why),
        },
        "remove-device" => remove(hub, req.device.trim()),
        "join-code" => match person(hub, &req.person) {
            Ok(person_id) => join_code(hub, &person_id),
            Err(why) => refuse(why),
        },
        _ => refuse("That is not a console command."),
    }
}

/// Works open or locked: everything but the names is in `box.db`.
fn devices(hub: &Hub, person_id: &str) -> String {
    hub.waiting_sweep();
    let list = hub.devices_of(person_id, "");
    let names = hub.store(person_id).and_then(|store| store.device_names().ok());
    let mut out = format!("Devices of {}:\n", shown(hub, person_id));
    if list.is_empty() {
        out.push_str("  none\n");
    }
    for d in &list {
        let name = match &names {
            Some(names) => names.get(&d.device_id).cloned().unwrap_or_default(),
            None => String::new(),
        };
        let name = if name.is_empty() { "-".to_string() } else { plain(&name) };
        let how = match d.how.as_str() {
            "claim" => "claimed the box",
            "code" => "joined with a code",
            "icloud" => "joined through iCloud",
            other => other,
        };
        let used = match d.last_used {
            0 => "never used".to_string(),
            at => format!("last used {}", iso(at)),
        };
        let mut line = format!("  {}  {name}  {how} {}, {used}", d.device_id, iso(d.created_at));
        if d.waiting {
            line.push_str(", waiting to be allowed");
        }
        if d.leased {
            line.push_str(", can open the box after a restart");
        }
        out.push_str(&line);
        out.push('\n');
    }
    if names.is_none() {
        out.push_str("Their data is locked, so the devices' names cannot be read.\n");
    }
    out
}

/// The same as a device removing another as lost. Works open or locked.
fn remove(hub: &Hub, device_id: &str) -> Reply {
    if device_id.is_empty() {
        return refuse("Say which device, by its id as `sprited devices` shows it.");
    }
    let (person_id, left) = match hub.console_remove(device_id) {
        Ok(removed) => removed,
        Err(e) => return refuse(format!("Not removed: {e}.")),
    };
    println!("sprited: a device was taken off at the box's console.");
    let who = shown(hub, &person_id);
    let mut out = format!(
        "Removed {device_id} of {who} as lost. Its requests are refused from now on; its lease, its push target and any join code it made are gone. \
         Joining through iCloud is off for this person until one of their devices switches it on again.\n"
    );
    if left == 0 {
        out.push_str(&if hub.store(&person_id).is_some() {
            format!(
                "That was the last device of {who}. Their data can now only be opened by a device that joins with a code \
                 from `sprited join-code`, and only while the box stays open: once it is locked or restarted without a join, nothing opens it.\n"
            )
        } else {
            format!(
                "That was the last device of {who}, and their data is locked. A join code can only be made while it is open, \
                 so nothing on this box can open it now.\n"
            )
        });
    }
    done(out)
}

fn join_code(hub: &Hub, person_id: &str) -> Reply {
    let who = shown(hub, person_id);
    let Some(made) = hub.console_join_code(person_id) else {
        return refuse(format!(
            "The data of {who} is locked, so no join code can be made: the box does not have the keys a new device needs. \
             Open it from one of their devices first."
        ));
    };
    println!("sprited: a join code was made at the box's console.");
    let minutes = sprite_proto::JOIN_CODE_SECS / 60;
    done(format!(
        "Join code for {who}: {}\nLink:      {}\nIt lets one device in, for {minutes} minutes, and replaces any code made for this person before.\n\
         In the Sprite app choose \"Join my Sprite\" and type the code, or open the link.\n",
        made.code, made.link
    ))
}

// ---- the command's side ----

/// Send one command to the box that runs on this data folder.
pub fn ask(data_dir: &Path, req: &Request) -> Result<Reply> {
    let path = socket_path(data_dir);
    let mut stream = std::os::unix::net::UnixStream::connect(&path).with_context(|| {
        format!(
            "No box answers at {}. Run this on the box's machine, as the box's account, while it runs \
             (SPRITE_DATA says where its data is)",
            path.display()
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).context("the box did not answer")?;
    serde_json::from_str(&reply).context("the box gave an answer this version does not know")
}

/// Run a console command given on the command line. The exit code.
pub fn command(args: &[String]) -> i32 {
    let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
    let req = match (arg(0).as_str(), args.len()) {
        ("devices", 1 | 2) | ("join-code", 1 | 2) => Request {
            command: arg(0),
            person: arg(1),
            device: String::new(),
        },
        ("remove-device", 2) => Request {
            command: arg(0),
            person: String::new(),
            device: arg(1),
        },
        // These two ask the box nothing: they open and connect to nothing.
        ("--version" | "-V", 1) => {
            println!("sprited {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        ("help" | "--help" | "-h", 1) => {
            println!("{USAGE}");
            return 0;
        }
        // Anything else is refused here; it never goes on to start a box.
        _ => {
            eprintln!(
                "sprited: not a command: {}\n{USAGE}",
                args.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>().join(" ")
            );
            return 2;
        }
    };
    let data_dir = PathBuf::from(std::env::var("SPRITE_DATA").unwrap_or_else(|_| "/data".to_string()));
    match ask(&data_dir, &req) {
        Ok(reply) if reply.ok => {
            print!("{}", reply.text);
            0
        }
        Ok(reply) => {
            eprintln!("{}", reply.text);
            1
        }
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_break_out_of_its_line() {
        assert_eq!(plain("Kitchen tablet (old) é 手机"), "Kitchen tablet (old) é 手机");
        assert_eq!(plain("a\nb\r\tc"), "a\\u{a}b\\u{d}\\u{9}c");
        assert_eq!(plain("\x1b[2K\x1b[1Agone\x07\u{9b}"), "\\u{1b}[2K\\u{1b}[1Agone\\u{7}\\u{9b}");
        assert_eq!(plain("x\u{202e}y\u{2028}z\u{200b}"), "x\\u{202e}y\\u{2028}z\\u{200b}");
        // What is written out cannot be typed in to look the same.
        assert_eq!(plain("a\\u{a}b"), "a\\\\u{a}b");
    }

    #[test]
    fn with_several_people_one_must_be_named() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(&crate::Config::new(dir.path(), "127.0.0.1:0".parse().unwrap()), None).unwrap();
        assert!(person(&hub, "").unwrap_err().contains("not claimed"));

        let add = |id: &str, at: i64| {
            hub.db()
                .execute("INSERT INTO people (id, role, created_at) VALUES (?1, 'member', ?2)", rusqlite::params![id, at])
                .unwrap();
        };
        add("p_one", 1);
        assert_eq!(person(&hub, "").unwrap(), "p_one", "the only person need not be named");
        assert_eq!(person(&hub, " p_one ").unwrap(), "p_one");

        add("p_two", 2);
        let why = person(&hub, "").unwrap_err();
        assert!(why.contains("several people") && why.contains("p_one") && why.contains("p_two"), "{why}");
        assert_eq!(person(&hub, "p_two").unwrap(), "p_two");
        assert!(person(&hub, "p_three").is_err());
        // Locked, nobody has a name to go by, and no code is made.
        assert!(person(&hub, "Noor").is_err());
        assert!(!join_code(&hub, "p_two").ok);
        assert!(
            !answer(
                &hub,
                &Request {
                    command: "join-code".into(),
                    ..Default::default()
                }
            )
            .ok
        );
    }
}
