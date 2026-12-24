//! Keeps one git process from using up all of the machine's memory. What
//! people push decides how much git needs: a few kilobytes can unpack to
//! gigabytes, and merging or packing large files holds them in memory.

use std::sync::OnceLock;

/// The memory there is for keel: the machine's, or less if the service or
/// container it runs in is limited to less. `None` if that can't be told.
pub fn total_memory() -> Option<u64> {
    static TOTAL: OnceLock<Option<u64>> = OnceLock::new();
    *TOTAL.get_or_init(|| {
        let machine = meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
        let groups = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let limits = group_files(&groups).into_iter().filter_map(|file| std::fs::read_to_string(file).ok()?.trim().parse().ok());
        Some(limits.fold(machine, u64::min))
    })
}

/// `MemTotal` in bytes, from `/proc/meminfo`.
fn meminfo(text: &str) -> Option<u64> {
    let kib = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().strip_suffix("kB")?;
    kib.trim().parse::<u64>().ok()?.checked_mul(1024)
}

/// The files with the memory limits of the groups listed in
/// `/proc/self/cgroup`, and of the groups those are in.
fn group_files(groups: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in groups.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(_), Some(kinds), Some(path)) = (fields.next(), fields.next(), fields.next()) else { continue };
        let (root, file) = match kinds {
            "" => ("/sys/fs/cgroup", "memory.max"),
            _ if kinds.split(',').any(|k| k == "memory") => ("/sys/fs/cgroup/memory", "memory.limit_in_bytes"),
            _ => continue,
        };
        let mut path = path.trim_end_matches('/');
        loop {
            files.push(format!("{root}{path}/{file}"));
            let Some((parent, _)) = path.rsplit_once('/') else { break };
            path = parent;
        }
    }
    files
}

/// The least that a git process may use, however little memory there is.
const MIN_LIMIT: u64 = 512 << 20;

/// How much memory one git process may use: a quarter of what there is.
pub fn process_limit() -> Option<u64> {
    total_memory().map(|total| (total / 4).max(MIN_LIMIT))
}

/// Limits the memory that the process `id`, which was just started, and
/// everything it starts from now on may use to [`process_limit`] each. git
/// ends with an error ("out of memory") when it needs more. The files it
/// maps, which is how it reads packs, don't count.
pub fn limit_memory(id: u32) {
    if let Some(bytes) = process_limit() {
        limit_memory_to(id, bytes);
    }
}

/// Like [`limit_memory`], to so many bytes.
#[cfg(target_os = "linux")]
pub(crate) fn limit_memory_to(id: u32, bytes: u64) {
    let Ok(id) = libc::pid_t::try_from(id) else { return };
    // 0 would be keel itself.
    if id > 0 {
        let limit = libc::rlimit { rlim_cur: bytes, rlim_max: bytes };
        // SAFETY: reads `limit`, and accesses no other memory of ours.
        unsafe { libc::prlimit(id, libc::RLIMIT_DATA, &limit, std::ptr::null_mut()) };
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn limit_memory_to(_: u32, _: u64) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_there_is() {
        assert_eq!(meminfo("MemTotal:       2048 kB\nMemFree: 5 kB\n"), Some(2 << 20));
        assert_eq!(
            group_files("0::/system.slice/keel.service\n"),
            [
                "/sys/fs/cgroup/system.slice/keel.service/memory.max",
                "/sys/fs/cgroup/system.slice/memory.max",
                "/sys/fs/cgroup/memory.max"
            ]
        );
        // In a container, and the older groups.
        assert_eq!(group_files("0::/\n"), ["/sys/fs/cgroup/memory.max"]);
        assert_eq!(
            group_files("5:cpu,memory:/docker/ab\n3:pids:/docker/ab\n"),
            [
                "/sys/fs/cgroup/memory/docker/ab/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/docker/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/memory.limit_in_bytes"
            ]
        );
        #[cfg(target_os = "linux")]
        assert!(process_limit().unwrap() >= MIN_LIMIT);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn limits_what_git_uses() {
        use std::io::Write;
        // git reads what it hashes from a pipe into memory.
        let hash = |bytes: usize| {
            let mut child = crate::command()
                .args(["hash-object", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            limit_memory_to(child.id(), 32 << 20);
            let _ = child.stdin.take().unwrap().write_all(&vec![0; bytes]);
            child.wait_with_output().unwrap()
        };
        assert!(hash(1 << 20).status.success());
        let failed = hash(100 << 20);
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).to_lowercase().contains("out of memory"), "{failed:?}");
    }
}
