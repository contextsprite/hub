//! `sprite-init`: process 1 of the Sprite container.
//!
//! It starts `sprited`, passes stop signals on, reaps orphaned processes and
//! restarts `sprited` if it dies. It also outlives `sprited`, which gives it
//! two more jobs:
//!
//! - It keeps the unlocked keys. `sprited` hands each key over when a phone
//!   unlocks the box and asks for them back when it starts, so swapping
//!   `sprited` locks nobody. The keys are only ever in memory, and a restart
//!   of the container forgets them.
//! - It installs releases. `sprited` downloads a release into the data
//!   folder and asks for a swap. `sprite-init` checks the signature against
//!   the release keys in the read-only image, runs exactly the bytes it
//!   checked, and puts the previous version back if the new one does not
//!   report ready in time or keeps dying.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use signal_hook::consts::{SIGINT, SIGTERM};
use sprite_proto::update::{MANIFEST_FILE, Manifest, SIGNATURE_FILE, UpdateResult, parse_keys, verify_manifest, verify_release};

/// Give up when `sprited` dies this many times, each within a minute of
/// starting, so a broken install shows up as a stopped container.
const MAX_QUICK_DEATHS: u32 = 5;
/// A release from the data folder that dies this many times in a row right
/// after starting is put aside for the version before it.
const RELEASE_QUICK_DEATHS: u32 = 3;
/// How long a new release has to report ready before it is rolled back.
const READY_SECS: u64 = 20;
/// How long `sprited` has to stop when asked.
const STOP_SECS: u64 = 10;

/// What to run as `sprited`.
enum Program {
    /// The one in the image.
    Baseline,
    /// A release from the data folder, held as the bytes that were checked.
    Release { manifest: Manifest, bytes: Vec<u8> },
}

impl Program {
    fn counter(&self, baseline: u64) -> u64 {
        match self {
            Program::Baseline => baseline,
            Program::Release { manifest, .. } => manifest.counter,
        }
    }

    fn name(&self) -> String {
        match self {
            Program::Baseline => "the version in the image".into(),
            Program::Release { manifest, .. } => format!("release {}", manifest.version),
        }
    }
}

struct Running {
    child: Child,
    sock: UnixDatagram,
    started: Instant,
    ready: bool,
}

enum Event {
    /// `sprited` exited; how.
    Exited(String),
    Ready,
    /// A checked release is waiting to be swapped in.
    Swap(Program),
    Stop,
    Timeout,
}

struct Init {
    baseline: String,
    /// The counter of the release in the image; 0 when it carries none.
    baseline_counter: u64,
    updates: PathBuf,
    release_keys: Vec<[u8; 32]>,
    /// Unlocked keys by name, as `sprited` handed them over.
    kept: BTreeMap<String, String>,
    stop: Arc<AtomicBool>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn main() -> ExitCode {
    let var = |k: &str, default: &str| std::env::var(k).unwrap_or_else(|_| default.to_string());
    // The keys live in this process's memory: keep them out of core dumps.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
    unsafe { libc::umask(0o077) };
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGTERM, SIGINT] {
        signal_hook::flag::register(sig, stop.clone()).expect("signal handler");
    }
    let baseline = var("SPRITE_SPRITED", "/usr/lib/sprite/sprited");
    let release_keys = parse_keys(&std::fs::read_to_string(var("SPRITE_RELEASE_KEYS", "/usr/lib/sprite/release.keys")).unwrap_or_default());
    let mut init = Init {
        // The image says which release it is, by a manifest beside `sprited`
        // or by the counter it was built with.
        baseline_counter: baseline_counter(Path::new(&baseline), &release_keys).max(var("SPRITE_RELEASE_COUNTER", "0").parse().unwrap_or(0)),
        baseline,
        updates: PathBuf::from(var("SPRITE_DATA", "/data")).join("updates"),
        release_keys,
        kept: BTreeMap::new(),
        stop,
    };
    init.run()
}

/// The image may carry the manifest of the release it was built from, next
/// to `sprited`. Then a box never swaps to an older release than its image.
fn baseline_counter(baseline: &Path, keys: &[[u8; 32]]) -> u64 {
    let Some(dir) = baseline.parent() else {
        return 0;
    };
    let (Ok(manifest), Ok(sig)) = (std::fs::read(dir.join(MANIFEST_FILE)), std::fs::read_to_string(dir.join(SIGNATURE_FILE))) else {
        return 0;
    };
    verify_manifest(&manifest, &sig, keys).map(|m| m.counter).unwrap_or(0)
}

impl Init {
    fn run(&mut self) -> ExitCode {
        let mut program = self.installed().unwrap_or(Program::Baseline);
        let mut quick_deaths = 0;
        loop {
            let mut running = match self.start(&program) {
                Ok(running) => running,
                Err(e) => {
                    eprintln!("sprite-init: cannot start {}: {e}", program.name());
                    if matches!(program, Program::Baseline) {
                        return ExitCode::from(1);
                    }
                    program = self.put_aside(&program, "it could not be started");
                    continue;
                }
            };
            // Watch this `sprited`, and any release swapped in over it.
            let status = loop {
                match self.pump(&mut running, None, program.counter(self.baseline_counter)) {
                    Event::Stop => {
                        self.halt(&mut running);
                        return ExitCode::SUCCESS;
                    }
                    Event::Exited(status) => break status,
                    Event::Swap(candidate) => match self.swap(&mut running, candidate) {
                        Ok((new_running, new_program)) => {
                            running = new_running;
                            program = new_program;
                            quick_deaths = 0;
                        }
                        // Rolled back: start what ran before.
                        Err(()) => break "stopped for an update that was rolled back".into(),
                    },
                    Event::Ready | Event::Timeout => {}
                }
            };
            if self.stop.load(Ordering::Relaxed) {
                return ExitCode::SUCCESS;
            }
            if status.starts_with("stopped for an update") {
                continue;
            }
            eprintln!("sprite-init: sprited stopped ({status}); starting it again");
            if running.started.elapsed() < Duration::from_secs(60) {
                quick_deaths += 1;
                if matches!(program, Program::Release { .. }) && quick_deaths >= RELEASE_QUICK_DEATHS {
                    program = self.put_aside(&program, "it kept stopping right after it started");
                    quick_deaths = 0;
                    continue;
                }
                if quick_deaths >= MAX_QUICK_DEATHS {
                    eprintln!("sprite-init: sprited keeps stopping right after it starts; giving up");
                    return ExitCode::from(1);
                }
                std::thread::sleep(Duration::from_secs(quick_deaths as u64));
            } else {
                quick_deaths = 0;
            }
        }
    }

    // ---- running sprited ----

    fn start(&self, program: &Program) -> std::io::Result<Running> {
        let (mine, theirs) = UnixDatagram::pair()?;
        mine.set_nonblocking(true)?;
        // The child inherits its end; everything else stays closed to it.
        unsafe { libc::fcntl(theirs.as_raw_fd(), libc::F_SETFD, 0) };
        let mut command;
        // Held until the child has started: it runs from this descriptor.
        let _memory;
        match program {
            Program::Baseline => {
                command = Command::new(&self.baseline);
                _memory = None;
            }
            Program::Release { manifest, bytes } => {
                let file = memory_file(bytes)?;
                command = Command::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
                command
                    .arg0("sprited")
                    .env("SPRITE_RELEASE_VERSION", &manifest.version)
                    .env("SPRITE_RELEASE_COUNTER", manifest.counter.to_string());
                _memory = Some(file);
            }
        }
        let child = command.env("SPRITE_INIT_FD", theirs.as_raw_fd().to_string()).spawn()?;
        Ok(Running {
            child,
            sock: mine,
            started: Instant::now(),
            ready: false,
        })
    }

    /// Wait for the next thing worth acting on: `sprited` exits, reports
    /// ready, asks for a swap that checks out, a stop signal, or `deadline`.
    /// Key requests are answered on the way. As process 1, also collect any
    /// orphan that lands here.
    fn pump(&mut self, running: &mut Running, deadline: Option<Instant>, running_counter: u64) -> Event {
        let pid = running.child.id() as libc::pid_t;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut status = 0;
            let done = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if done == pid {
                return Event::Exited(if libc::WIFEXITED(status) {
                    format!("exit code {}", libc::WEXITSTATUS(status))
                } else {
                    format!("signal {}", libc::WTERMSIG(status))
                });
            }
            if done > 0 {
                continue;
            }
            if self.stop.load(Ordering::Relaxed) {
                return Event::Stop;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Event::Timeout;
            }
            match running.sock.recv(&mut buf) {
                Ok(n) => {
                    let message = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let mut words = message.split_whitespace();
                    let mut event = None;
                    let reply = match (words.next(), words.next(), words.next()) {
                        (Some("put"), Some(name), Some(key)) if key.len() == 64 && name.len() <= 64 => {
                            self.kept.insert(name.to_string(), key.to_string());
                            "ok".to_string()
                        }
                        (Some("forget"), Some(name), None) => {
                            self.kept.remove(name);
                            "ok".to_string()
                        }
                        (Some("list"), None, None) => {
                            let pairs: Vec<String> = self.kept.iter().map(|(name, key)| format!("{name}={key}")).collect();
                            format!("ok {}", pairs.join(" "))
                        }
                        (Some("ready"), None, None) => {
                            running.ready = true;
                            event = Some(Event::Ready);
                            "ok".to_string()
                        }
                        (Some("swap"), None, None) => match self.incoming(running_counter) {
                            Ok(candidate) => {
                                let reply = format!("ok {}", candidate.name());
                                event = Some(Event::Swap(candidate));
                                reply
                            }
                            Err(why) => {
                                self.record("", "refused", &why);
                                let _ = std::fs::remove_dir_all(self.updates.join("incoming"));
                                format!("err {why}")
                            }
                        },
                        _ => "err sprite-init does not know that request".to_string(),
                    };
                    let _ = running.sock.send(reply.as_bytes());
                    if let Some(event) = event {
                        return event;
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    /// Ask `sprited` to stop, and make it if it takes too long.
    fn halt(&mut self, running: &mut Running) {
        let pid = running.child.id() as libc::pid_t;
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let asked = Instant::now();
        loop {
            match running.child.try_wait() {
                Ok(None) if asked.elapsed() > Duration::from_secs(STOP_SECS) => {
                    let _ = running.child.kill();
                    let _ = running.child.wait();
                    return;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                _ => return,
            }
        }
    }

    // ---- releases ----

    fn read_release(&self, dir: &Path, newer_than: u64) -> Result<Program, String> {
        let read = |name: &str| std::fs::read(dir.join(name)).map_err(|_| format!("the release is missing {name}"));
        let (manifest, signatures, bytes) = (read(MANIFEST_FILE)?, read(SIGNATURE_FILE)?, read("sprited")?);
        let manifest =
            verify_release(&manifest, &String::from_utf8_lossy(&signatures), &self.release_keys, &bytes, newer_than, now()).map_err(|e| e.to_string())?;
        Ok(Program::Release { manifest, bytes })
    }

    /// The release waiting in `updates/incoming`, if it checks out and is
    /// newer than what runs.
    fn incoming(&self, running_counter: u64) -> Result<Program, String> {
        self.read_release(&self.updates.join("incoming"), running_counter)
    }

    /// The release installed earlier, if it still checks out and is newer
    /// than the image. An expired release that is already installed keeps
    /// running: expiry stops installs, not a box that is up to date.
    fn installed(&self) -> Option<Program> {
        let dir = self.updates.join("current");
        if !dir.exists() {
            return None;
        }
        let read = |name: &str| std::fs::read(dir.join(name)).ok();
        let (manifest, signatures, bytes) = (read(MANIFEST_FILE)?, read(SIGNATURE_FILE)?, read("sprited")?);
        match verify_release(
            &manifest,
            &String::from_utf8_lossy(&signatures),
            &self.release_keys,
            &bytes,
            self.baseline_counter,
            0,
        ) {
            Ok(manifest) => Some(Program::Release { manifest, bytes }),
            Err(e) => {
                eprintln!("sprite-init: not running the installed release ({e}); using the version in the image");
                None
            }
        }
    }

    /// Stop the running `sprited`, start the candidate, and keep it if it
    /// reports ready in time. Otherwise remove it; the caller starts what
    /// ran before. The kept keys stay where they are either way.
    fn swap(&mut self, running: &mut Running, candidate: Program) -> Result<(Running, Program), ()> {
        let Program::Release { manifest, .. } = &candidate else {
            return Err(());
        };
        let version = manifest.version.clone();
        let counter = manifest.counter;
        println!("sprite-init: swapping sprited for release {version}");
        self.halt(running);
        let failed = |init: &Self, why: &str| {
            eprintln!("sprite-init: release {version} {why}; going back to the version before it");
            init.record(&version, "rolled_back", &format!("The new version {why}, so the previous one was put back."));
            let _ = std::fs::remove_dir_all(init.updates.join("incoming"));
        };
        let mut new_running = match self.start(&candidate) {
            Ok(running) => running,
            Err(e) => {
                failed(self, &format!("could not be started ({e})"));
                return Err(());
            }
        };
        let ready_timeout = std::env::var("SPRITE_TEST_READY_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ms| ms >= 100)
            .map(Duration::from_millis)
            .unwrap_or(Duration::from_secs(READY_SECS));
        let deadline = Instant::now() + ready_timeout;
        match self.pump(&mut new_running, Some(deadline), counter) {
            Event::Ready => {
                let (current, previous) = (self.updates.join("current"), self.updates.join("previous"));
                let _ = std::fs::remove_dir_all(&previous);
                let _ = std::fs::rename(&current, &previous);
                if let Err(e) = std::fs::rename(self.updates.join("incoming"), &current) {
                    eprintln!("sprite-init: could not keep release {version} for the next start: {e}");
                }
                self.record(&version, "installed", "");
                println!("sprite-init: release {version} is running");
                Ok((new_running, candidate))
            }
            Event::Stop => {
                self.halt(&mut new_running);
                Err(())
            }
            Event::Exited(status) => {
                failed(self, &format!("stopped as soon as it started ({status})"));
                Err(())
            }
            _ => {
                let _ = new_running.child.kill();
                let _ = new_running.child.wait();
                failed(self, &format!("did not come up within {READY_SECS} seconds"));
                Err(())
            }
        }
    }

    /// An installed release keeps dying: remove it and choose what to run
    /// instead, the release before it or the version in the image.
    fn put_aside(&self, program: &Program, why: &str) -> Program {
        let Program::Release { manifest, .. } = program else {
            return Program::Baseline;
        };
        eprintln!("sprite-init: release {} is put aside: {why}", manifest.version);
        self.record(&manifest.version, "rolled_back", &format!("The new version was removed because {why}."));
        let (current, previous) = (self.updates.join("current"), self.updates.join("previous"));
        let _ = std::fs::remove_dir_all(&current);
        let _ = std::fs::rename(&previous, &current);
        self.installed().unwrap_or(Program::Baseline)
    }

    /// Leave the outcome where `sprited` reads it for the app.
    fn record(&self, version: &str, result: &str, reason: &str) {
        let state = UpdateResult {
            version: version.to_string(),
            result: result.to_string(),
            reason: reason.to_string(),
            at: now(),
        };
        let _ = std::fs::create_dir_all(&self.updates);
        let tmp = self.updates.join("state.json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec(&state).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(tmp, self.updates.join("state.json"));
        }
    }
}

/// The checked bytes as a file that exists only in memory. Running from it
/// means the program that starts is the one whose signature was checked,
/// whatever happens to the data folder meanwhile, and it works when the data
/// volume does not allow running programs.
fn memory_file(bytes: &[u8]) -> std::io::Result<File> {
    let fd = unsafe { libc::memfd_create(c"sprited".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    Ok(file)
}
