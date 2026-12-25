//! `sprited` on the image's PATH: runs a console command with the release
//! the box actually runs.
//!
//! An update from the app leaves the image's `sprited` as it was and puts
//! the new one in `<data>/updates/current`. This picks that one when it
//! checks out exactly as `sprite-init` checks it, else the image's, and
//! becomes it with the arguments as given. It never starts a box: without
//! an argument it asks for the usage.

use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use sprite_proto::update::{MANIFEST_FILE, SIGNATURE_FILE, parse_keys, verify_manifest, verify_release};

fn main() -> ExitCode {
    let var = |k: &str, default: &str| std::env::var(k).unwrap_or_else(|_| default.to_string());
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        // Without a command `sprited` is the box, and the box already runs.
        args.push("--help".into());
    }
    let baseline = var("SPRITE_SPRITED", "/usr/lib/sprite/sprited");
    let keys = parse_keys(&std::fs::read_to_string(var("SPRITE_RELEASE_KEYS", "/usr/lib/sprite/release.keys")).unwrap_or_default());
    let current = PathBuf::from(var("SPRITE_DATA", "/data")).join("updates").join("current");
    let counter = baseline_counter(Path::new(&baseline), &keys).max(var("SPRITE_RELEASE_COUNTER", "0").parse().unwrap_or(0));

    let mut command;
    // What is being run, for the message if it cannot be.
    let running;
    // Held until this process becomes the release: it runs from this descriptor.
    let _memory;
    match installed(&current, &keys, counter).and_then(|bytes| memory_file(&bytes).ok()) {
        Some(file) => {
            command = Command::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
            command.arg0("sprited");
            running = current.join("sprited").display().to_string();
            _memory = Some(file);
        }
        None => {
            command = Command::new(&baseline);
            running = baseline;
            _memory = None;
        }
    }
    let e = command.args(args).exec();
    eprintln!("sprited: cannot run {running}: {e}");
    ExitCode::from(126)
}

/// The counter of the release the image was built from, as `sprite-init`
/// reads it: an installed release counts only when it is newer.
fn baseline_counter(baseline: &Path, keys: &[[u8; 32]]) -> u64 {
    let Some(dir) = baseline.parent() else {
        return 0;
    };
    let (Ok(manifest), Ok(sig)) = (std::fs::read(dir.join(MANIFEST_FILE)), std::fs::read_to_string(dir.join(SIGNATURE_FILE))) else {
        return 0;
    };
    verify_manifest(&manifest, &sig, keys).map(|m| m.counter).unwrap_or(0)
}

/// The installed release's `sprited`, if it is signed, whole and newer than
/// the image. The bytes checked are the bytes run.
fn installed(dir: &Path, keys: &[[u8; 32]], newer_than: u64) -> Option<Vec<u8>> {
    let read = |name: &str| std::fs::read(dir.join(name)).ok();
    let (manifest, signatures, bytes) = (read(MANIFEST_FILE)?, read(SIGNATURE_FILE)?, read("sprited")?);
    verify_release(&manifest, &String::from_utf8_lossy(&signatures), keys, &bytes, newer_than, 0).ok()?;
    Some(bytes)
}

fn memory_file(bytes: &[u8]) -> std::io::Result<File> {
    let fd = unsafe { libc::memfd_create(c"sprited".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    Ok(file)
}
