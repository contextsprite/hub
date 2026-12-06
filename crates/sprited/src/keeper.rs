//! The link to `sprite-init`, the container's first process.
//!
//! `sprite-init` outlives `sprited`: it keeps the unlocked keys while
//! `sprited` is swapped for a new version, so an update locks nobody. The
//! two talk over a socket pair that `sprite-init` hands down; nothing else
//! can reach it. Without `sprite-init` (a test, or `sprited` run by hand)
//! there is no keeper and every restart locks the box.

use std::os::fd::FromRawFd;
use std::os::unix::net::UnixDatagram;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

pub const FD_ENV: &str = "SPRITE_INIT_FD";
/// Set by `sprite-init` when it runs a release from the data folder.
pub const RELEASE_VERSION_ENV: &str = "SPRITE_RELEASE_VERSION";
pub const RELEASE_COUNTER_ENV: &str = "SPRITE_RELEASE_COUNTER";

pub struct Keeper {
    sock: Mutex<UnixDatagram>,
}

impl Keeper {
    /// The keeper `sprite-init` handed down, if it did.
    pub fn from_env() -> Option<Self> {
        let fd: i32 = std::env::var(FD_ENV).ok()?.parse().ok()?;
        // Only the first reader of the variable may take the descriptor.
        unsafe { std::env::remove_var(FD_ENV) };
        if fd < 3 || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return None;
        }
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        // Never outlive sprite-init: without it nothing supervises this process.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) };
        let sock = unsafe { UnixDatagram::from_raw_fd(fd) };
        sock.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
        Some(Keeper { sock: Mutex::new(sock) })
    }

    fn ask(&self, message: &str) -> Result<String> {
        let sock = self.sock.lock().unwrap_or_else(|e| e.into_inner());
        sock.send(message.as_bytes()).context("sprite-init is not listening")?;
        let mut buf = vec![0u8; 64 * 1024];
        let n = sock.recv(&mut buf).context("sprite-init did not answer")?;
        let reply = String::from_utf8_lossy(&buf[..n]).into_owned();
        match reply.split_once(' ').unwrap_or((reply.as_str(), "")) {
            ("ok", rest) => Ok(rest.to_string()),
            ("err", why) => bail!("{why}"),
            _ => Err(anyhow!("sprite-init gave an answer this version does not know")),
        }
    }

    /// Keep this key until told to forget it. `name` is a person's id or `household`.
    pub fn put(&self, name: &str, key: &[u8; 32]) {
        if let Err(e) = self.ask(&format!("put {name} {}", hex::encode(key))) {
            eprintln!("sprited: sprite-init did not take a key ({e}); an update would lock this person");
        }
    }

    pub fn forget(&self, name: &str) {
        let _ = self.ask(&format!("forget {name}"));
    }

    /// The keys kept from before this `sprited` started.
    pub fn list(&self) -> Vec<(String, [u8; 32])> {
        let Ok(reply) = self.ask("list") else {
            return Vec::new();
        };
        reply
            .split_whitespace()
            .filter_map(|pair| {
                let (name, key) = pair.split_once('=')?;
                Some((name.to_string(), hex::decode(key).ok()?.try_into().ok()?))
            })
            .collect()
    }

    /// Say that this `sprited` is up and has opened everything it has keys for.
    pub fn ready(&self) {
        let _ = self.ask("ready");
    }

    /// Ask for the release waiting in the data folder to be checked and run.
    /// On `Ok`, `sprite-init` stops this process next.
    pub fn swap(&self) -> Result<String> {
        self.ask("swap")
    }
}
