//! `sprite-init`: process 1 of the Sprite container.
//!
//! Today it starts `sprited`, passes stop signals on, reaps orphaned
//! processes and restarts `sprited` if it dies. From slice 2 it also holds
//! the unlocked keys, checks signatures, and swaps and rolls back `sprited`,
//! so an update never locks anyone.

use std::process::{Child, Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGINT, SIGTERM};

/// Give up when `sprited` dies this many times, each within a minute of
/// starting, so a broken install shows up as a stopped container.
const MAX_QUICK_DEATHS: u32 = 5;

fn main() -> ExitCode {
    let sprited = std::env::var("SPRITE_SPRITED").unwrap_or_else(|_| "/usr/lib/sprite/sprited".into());
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGTERM, SIGINT] {
        signal_hook::flag::register(sig, stop.clone()).expect("signal handler");
    }

    let mut quick_deaths = 0;
    loop {
        let started = Instant::now();
        let mut child = match Command::new(&sprited).spawn() {
            Ok(child) => child,
            Err(e) => {
                eprintln!("sprite-init: cannot start {sprited}: {e}");
                return ExitCode::from(1);
            }
        };
        let status = supervise(&mut child, &stop);
        if stop.load(Ordering::Relaxed) {
            return ExitCode::SUCCESS;
        }
        eprintln!("sprite-init: sprited stopped ({status}); starting it again");
        if started.elapsed() < Duration::from_secs(60) {
            quick_deaths += 1;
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

/// Wait for `sprited` to exit. On a stop signal, ask it to stop and give it
/// ten seconds. As process 1, also collect any orphan that lands on us.
fn supervise(child: &mut Child, stop: &AtomicBool) -> String {
    let pid = child.id() as libc::pid_t;
    let mut asked_at: Option<Instant> = None;
    loop {
        let mut status = 0;
        let done = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if done == pid {
            return if libc::WIFEXITED(status) {
                format!("exit code {}", libc::WEXITSTATUS(status))
            } else {
                format!("signal {}", libc::WTERMSIG(status))
            };
        }
        if done > 0 {
            continue;
        }
        if stop.load(Ordering::Relaxed) {
            match asked_at {
                None => {
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    asked_at = Some(Instant::now());
                }
                Some(t) if t.elapsed() > Duration::from_secs(10) => {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
