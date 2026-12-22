//! What machine the box runs on, as far as it can tell from inside: its
//! processor, memory, disk and graphics processors, and from those what
//! size of model it could run by itself. The image has no shell and no
//! tools, so everything is read from `/proc` and `/sys`.

use std::fs;
use std::path::Path;

use sprite_proto::{Accelerator, Machine};

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap_or_default().trim_matches(['\0', '\n', ' ']).to_string()
}

/// A line's value in a file of `Name: value` lines, such as `/proc/meminfo`.
fn value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == name).then_some(value.trim())
    })
}

/// A count of kB in `/proc/meminfo`, in MB.
fn meminfo_mb(text: &str, name: &str) -> u64 {
    value(text, name)
        .and_then(|v| v.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(0)
        / 1024
}

/// The memory a container is held to, in MB, from the text of its
/// control group's limit; none when there is no limit.
fn limit_mb(text: &str) -> Option<u64> {
    let bytes: u64 = text.trim().parse().ok()?;
    // Without a limit, older control groups give a number near the largest there is.
    (bytes < 1 << 50).then_some(bytes / (1024 * 1024))
}

/// The processor's name from `/proc/cpuinfo`: its own on x86, the
/// board's on ARM machines that give no other.
fn cpu_name(text: &str) -> String {
    ["model name", "Hardware", "Model"]
        .iter()
        .find_map(|name| value(text, name))
        .unwrap_or("")
        .to_string()
}

/// The largest memory window of a PCI device in MB, from its `resource`
/// file. A graphics processor shows its own memory this way when the
/// machine lets the window be as large as the memory; when it does not,
/// the window is 256 MB and says nothing.
fn window_mb(resource: &str) -> u64 {
    resource
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace().map(|p| u64::from_str_radix(p.trim_start_matches("0x"), 16).ok());
            let (start, end) = (parts.next()??, parts.next()??);
            (end > start).then(|| (end - start + 1) / (1024 * 1024))
        })
        .max()
        .unwrap_or(0)
}

fn maker(vendor: &str) -> String {
    match vendor {
        "0x10de" => "NVIDIA".into(),
        "0x1002" => "AMD".into(),
        "0x8086" => "Intel".into(),
        other => other.to_string(),
    }
}

/// The graphics processors under `/sys/class/drm`.
fn accelerators() -> Vec<Accelerator> {
    let mut found = Vec::new();
    let Ok(cards) = fs::read_dir("/sys/class/drm") else {
        return found;
    };
    let mut cards: Vec<_> = cards.flatten().map(|c| c.path()).collect();
    cards.sort();
    for card in cards {
        let name = card.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        // `card0` is a processor; `card0-HDMI-A-1` is one of its plugs.
        if !name
            .strip_prefix("card")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        {
            continue;
        }
        let device = card.join("device");
        let vendor = read(device.join("vendor"));
        if vendor.is_empty() {
            continue;
        }
        // AMD's driver says how much memory the processor has; for the
        // others the size of its window is the best there is.
        let own = read(device.join("mem_info_vram_total")).parse::<u64>().map_or(0, |b| b / (1024 * 1024));
        let window = window_mb(&read(device.join("resource")));
        let slot = fs::canonicalize(&device)
            .ok()
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .unwrap_or_default();
        let said = read(format!("/proc/driver/nvidia/gpus/{slot}/information"));
        found.push(Accelerator {
            maker: maker(&vendor),
            name: value(&said, "Model").unwrap_or("").to_string(),
            memory_mb: if own > 0 {
                own
            } else if window >= 1024 {
                window
            } else {
                0
            },
        });
    }
    found
}

/// What size of model a machine could run by itself.
fn local_models(cores: u32, memory_usable_mb: u64, accelerators: &[Accelerator]) -> &'static str {
    if accelerators.iter().any(|a| a.memory_mb >= 8000) {
        "large"
    } else if memory_usable_mb >= 7000 && cores >= 4 {
        "small"
    } else {
        "none"
    }
}

/// All and free space where a folder is, in MB.
fn disk_mb(dir: &Path) -> (u64, u64) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return (0, 0);
    };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a C string that lives through the call and `stat` is a zeroed statvfs.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return (0, 0);
    }
    let block = stat.f_frsize as u64;
    (stat.f_blocks as u64 * block / (1024 * 1024), stat.f_bavail as u64 * block / (1024 * 1024))
}

/// The machine, looked at now. `data` is where the box keeps its data.
pub fn look(data: &Path) -> Machine {
    let meminfo = read("/proc/meminfo");
    let memory_mb = meminfo_mb(&meminfo, "MemTotal");
    let limit = limit_mb(&read("/sys/fs/cgroup/memory.max")).or_else(|| limit_mb(&read("/sys/fs/cgroup/memory/memory.limit_in_bytes")));
    let memory_usable_mb = limit.map_or(memory_mb, |l| l.min(memory_mb));
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    let device = [read("/proc/device-tree/model"), read("/sys/class/dmi/id/product_name")]
        .into_iter()
        .find(|d| !d.is_empty())
        .unwrap_or_default();
    let accelerators = accelerators();
    let (disk_mb, disk_free_mb) = disk_mb(data);
    Machine {
        arch: std::env::consts::ARCH.to_string(),
        cpu: cpu_name(&read("/proc/cpuinfo")),
        cores,
        device,
        kernel: read("/proc/sys/kernel/osrelease"),
        container: Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists(),
        memory_mb,
        memory_usable_mb,
        memory_free_mb: meminfo_mb(&meminfo, "MemAvailable").min(memory_usable_mb),
        disk_mb,
        disk_free_mb,
        local_models: local_models(cores, memory_usable_mb, &accelerators).to_string(),
        accelerators,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_of_a_machine_are_read() {
        let meminfo = "MemTotal:       16601808 kB\nMemFree:          210000 kB\nMemAvailable:   12288000 kB\n";
        assert_eq!((meminfo_mb(meminfo, "MemTotal"), meminfo_mb(meminfo, "MemAvailable")), (16212, 12000));
        assert_eq!(meminfo_mb(meminfo, "Nothing"), 0);

        assert_eq!(limit_mb("max\n"), None);
        assert_eq!(limit_mb("9223372036854771712\n"), None);
        assert_eq!(limit_mb("2147483648\n"), Some(2048));

        assert_eq!(cpu_name("processor\t: 0\nmodel name\t: A Fast 16-Core Processor\n"), "A Fast 16-Core Processor");
        assert_eq!(
            cpu_name("processor\t: 0\nBogoMIPS\t: 108.00\n\nModel\t\t: Raspberry Pi 5 Model B Rev 1.1\n"),
            "Raspberry Pi 5 Model B Rev 1.1"
        );

        // A 64 MB window, a 16 GB one, and an unused line.
        let resource = "0x00000000f0000000 0x00000000f3ffffff 0x0000000000040200\n\
                        0x000000f800000000 0x000000fbffffffff 0x000000000014220c\n\
                        0x0000000000000000 0x0000000000000000 0x0000000000000000\n";
        assert_eq!(window_mb(resource), 16384);
        assert_eq!(window_mb(""), 0);
    }

    #[test]
    fn what_a_machine_could_run_follows_its_memory() {
        let card = |memory_mb| Accelerator {
            maker: "NVIDIA".into(),
            name: String::new(),
            memory_mb,
        };
        assert_eq!(local_models(4, 3800, &[]), "none");
        assert_eq!(local_models(4, 16000, &[]), "small");
        assert_eq!(local_models(2, 16000, &[]), "none");
        assert_eq!(local_models(4, 3800, &[card(0)]), "none");
        assert_eq!(local_models(32, 60000, &[card(2048), card(16384)]), "large");
    }

    #[test]
    fn this_machine_can_be_looked_at() {
        let machine = look(Path::new("/"));
        assert!(!machine.arch.is_empty() && machine.cores >= 1, "{machine:?}");
        assert!(machine.memory_usable_mb <= machine.memory_mb, "{machine:?}");
        assert!(["none", "small", "large"].contains(&machine.local_models.as_str()));
    }
}
