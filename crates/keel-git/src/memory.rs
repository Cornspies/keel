//! Keeps git from using up all of the machine's memory. What people push
//! decides how much git needs: a few kilobytes can unpack to gigabytes, and
//! merging or packing large files holds them in memory. Each process has a
//! limit, and [`watch`] keeps an eye on what all of them have together.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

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

/// The least that git may use, however little memory there is.
const MIN_LIMIT: u64 = 512 << 20;

/// How much memory git may use: half of what there is, whether by one
/// process or by all of them together (see [`watch`]).
pub(crate) fn git_limit() -> Option<u64> {
    total_memory().map(|total| (total / 2).max(MIN_LIMIT))
}

/// How many clones, fetches and pushes git should serve at once, of at most
/// `most`: fewer if there's little memory. Most take less than this each,
/// and clones of a few dozen of the newest commits up to twice as much. If
/// it's still too much, [`watch`] stops some of them.
pub fn at_once(most: usize) -> usize {
    const EACH: u64 = 64 << 20;
    let room = git_limit().map_or(u64::MAX, |limit| limit / EACH);
    usize::try_from(room).map_or(most, |room| room.min(most))
}

/// Limits the memory that the process `id`, which was just started, and
/// everything it starts from now on may each use. git ends with an error
/// ("out of memory") when it needs more. The files it maps, which is how it
/// reads packs, don't count.
fn limit_memory(id: u32) {
    if let Some(bytes) = git_limit() {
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

/// Whose git it is. If all git together needs too much memory, whoever has
/// the most of it gives some up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Whose {
    /// keel's own: for pages, merges, mirrors, or to keep repositories in
    /// order.
    Keel,
    /// Of all who aren't signed in.
    Anonymous,
    /// An account's, by its id.
    Account(i64),
    /// Of a repository's deploy keys that stand for no account, by the
    /// repository's id.
    Repo(i64),
}

/// Whether git was stopped because there wasn't enough memory for it.
#[derive(Clone, Debug, Default)]
pub struct Stopped(Arc<AtomicBool>);

impl Stopped {
    pub fn is(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Watches the memory of git, which was just started as process `leader`
/// and leads a process group, and of everything it starts, until what this
/// returns is dropped: once git has ended.
///
/// Each process has a limit of its own. If all that are watched need more
/// than that together, the largest of whoever has the most is stopped, until
/// the others have enough: many clones that each need a lot, or pushes that
/// unpack to much more than was sent, would leave nothing for keel itself.
pub fn watch(leader: u32, whose: Whose) -> Watched {
    limit_memory(leader);
    all().add(leader, whose)
}

fn all() -> &'static Arc<Watch> {
    static ALL: OnceLock<Arc<Watch>> = OnceLock::new();
    ALL.get_or_init(|| Arc::new(Watch::new(git_limit().unwrap_or(u64::MAX))))
}

/// Asks all git to stop that runs, or is started from now on, if it's one of
/// those that `which` picks: for when keel itself ends, as it would go on
/// without it.
pub fn stop_running(which: fn(Whose) -> bool) {
    all().stop(which);
}

/// See [`watch`].
pub struct Watched {
    watch: Arc<Watch>,
    id: u64,
    stopped: Stopped,
}

impl Watched {
    pub fn stopped(&self) -> &Stopped {
        &self.stopped
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.watch.lock().running.remove(&self.id);
    }
}

/// All git that runs.
struct Watch {
    /// How much memory it may use together.
    most: u64,
    groups: Mutex<Groups>,
    /// Told when git is started.
    started: Condvar,
}

#[derive(Default)]
struct Groups {
    next_id: u64,
    running: HashMap<u64, Group>,
    /// Whether there's a thread that looks after them.
    looked_after: bool,
    /// Whose git isn't to run any more (see [`stop_running`]).
    over: Option<fn(Whose) -> bool>,
}

/// A git process with everything it started.
struct Group {
    leader: u32,
    whose: Whose,
    stopped: Stopped,
    /// When it was asked to stop, if it was.
    asked: Option<Instant>,
}

/// Memory isn't filled faster than this by each processor, in bytes a
/// second.
const FASTEST: u64 = 2 << 30;

impl Watch {
    fn new(most: u64) -> Self {
        Self { most, groups: Mutex::default(), started: Condvar::new() }
    }

    fn lock(&self) -> MutexGuard<'_, Groups> {
        self.groups.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(self: &Arc<Self>, leader: u32, whose: Whose) -> Watched {
        let mut groups = self.lock();
        let id = groups.next_id;
        groups.next_id += 1;
        let stopped = Stopped::default();
        groups.running.insert(id, Group { leader, whose, stopped: stopped.clone(), asked: None });
        if groups.over.is_some_and(|over| over(whose)) {
            crate::stop_group(leader);
        }
        if cfg!(target_os = "linux") && !groups.looked_after {
            let watch = self.clone();
            // Without the thread, there are still the limits for each.
            groups.looked_after = std::thread::Builder::new().name("git-memory".into()).spawn(move || watch.run()).is_ok();
        }
        drop(groups);
        self.started.notify_one();
        Watched { watch: self.clone(), id, stopped }
    }

    fn stop(&self, which: fn(Whose) -> bool) {
        let mut groups = self.lock();
        groups.over = Some(which);
        for group in groups.running.values().filter(|group| which(group.whose)) {
            crate::stop_group(group.leader);
        }
    }

    /// Looks again and again how much memory git has, while any runs: the
    /// less is left, the sooner.
    fn run(&self) {
        let (mut left, mut took) = (self.most, Duration::ZERO);
        loop {
            {
                let mut groups = self.lock();
                while groups.running.is_empty() {
                    groups = self.started.wait(groups).unwrap_or_else(PoisonError::into_inner);
                    left = self.most;
                }
            }
            // What was just started has nothing yet, and most of it is done
            // before it's looked at. Looking takes little of the time.
            let pause = until_used_up(left).clamp(Duration::from_millis(10), Duration::from_millis(250));
            std::thread::sleep(pause.max(took * 20));
            let started = Instant::now();
            left = self.look();
            took = started.elapsed();
        }
    }

    /// Stops what's too much. Returns how much is left for the others.
    fn look(&self) -> u64 {
        let leaders: Vec<(u64, u32)> = self.lock().running.iter().map(|(id, group)| (*id, group.leader)).collect();
        let families = families();
        let used: Vec<(u64, u64)> = leaders.into_iter().map(|(id, leader)| (id, memory_of(leader, families.as_ref()))).collect();

        let mut groups = self.lock();
        let mut going_on = Vec::new();
        for (id, bytes) in used {
            // Unless it ended meanwhile.
            let Some(group) = groups.running.get(&id) else { continue };
            match group.asked {
                // Its memory is about to be free.
                Some(asked) if asked.elapsed() > crate::STOP_GRACE => crate::kill_group(group.leader),
                Some(_) => {}
                None => going_on.push((id, group.whose, bytes)),
            }
        }
        for id in too_much(&mut going_on, self.most) {
            if let Some(group) = groups.running.get_mut(&id) {
                group.stopped.0.store(true, Ordering::Relaxed);
                group.asked = Some(Instant::now());
                crate::stop_group(group.leader);
            }
        }
        self.most.saturating_sub(going_on.iter().map(|(_, _, bytes)| bytes).sum())
    }
}

/// How long `bytes` of memory last at least.
fn until_used_up(bytes: u64) -> Duration {
    static CORES: OnceLock<u64> = OnceLock::new();
    let cores = *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get() as u64));
    Duration::from_millis(bytes / (FASTEST / 1000 * cores))
}

/// Takes out of `running` (ids, whose they are, and their memory) what has to
/// stop for the others to have no more than `most` together: the largest of
/// whoever has the most, again and again.
fn too_much(running: &mut Vec<(u64, Whose, u64)>, most: u64) -> Vec<u64> {
    let mut stop = Vec::new();
    while running.iter().map(|(_, _, bytes)| bytes).sum::<u64>() > most {
        let mut each = HashMap::<Whose, u64>::new();
        for (_, whose, bytes) in running.iter() {
            *each.entry(*whose).or_default() += bytes;
        }
        let largest = running.iter().enumerate().max_by_key(|(_, (_, whose, bytes))| (each[whose], *bytes));
        let Some((i, _)) = largest else { break };
        stop.push(running.swap_remove(i).0);
    }
    stop
}

/// How much memory the process `id` and everything it started have to
/// themselves: without the files that they map.
fn memory_of(id: u32, families: Option<&HashMap<u32, Vec<u32>>>) -> u64 {
    let (mut bytes, mut processes) = (0, vec![id]);
    while let Some(id) = processes.pop() {
        bytes += private_memory(id);
        match families {
            Some(families) => processes.extend(families.get(&id).into_iter().flatten()),
            None => processes.extend(children(id)),
        }
    }
    bytes
}

fn private_memory(id: u32) -> u64 {
    static PAGE: OnceLock<u64> = OnceLock::new();
    // SAFETY: takes and returns a number.
    let page = *PAGE.get_or_init(|| unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.try_into().unwrap_or(4096));
    // In pages: all of it, what's in memory, and what of that is of files.
    let Ok(statm) = std::fs::read_to_string(format!("/proc/{id}/statm")) else { return 0 };
    let mut pages = statm.split(' ').skip(1).map(|n| n.parse::<u64>().unwrap_or(0));
    let (resident, shared) = (pages.next().unwrap_or(0), pages.next().unwrap_or(0));
    resident.saturating_sub(shared) * page
}

/// The processes that the process `id` started.
fn children(id: u32) -> Vec<u32> {
    let threads = std::fs::read_dir(format!("/proc/{id}/task")).into_iter().flatten().flatten();
    let lists = threads.filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok());
    lists.flat_map(|list| list.split_ascii_whitespace().filter_map(|id| id.parse().ok()).collect::<Vec<_>>()).collect()
}

/// All [`children`] by who started them, if the kernel doesn't list them for
/// each process (it's an option when it's built, usually chosen).
fn families() -> Option<HashMap<u32, Vec<u32>>> {
    static LISTED: OnceLock<bool> = OnceLock::new();
    let listed = *LISTED.get_or_init(|| std::path::Path::new("/proc/thread-self/children").exists());
    (!listed).then(find_families)
}

fn find_families() -> HashMap<u32, Vec<u32>> {
    let mut families = HashMap::<u32, Vec<u32>>::new();
    for process in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(id) = process.file_name().to_str().and_then(|name| name.parse().ok()) else { continue };
        // `12 (name) S 3 …`: the parent is the second field after the name,
        // which can have anything in it.
        let parent = std::fs::read_to_string(process.path().join("stat")).ok().and_then(|stat| {
            let (_, fields) = stat.rsplit_once(')')?;
            fields.split_ascii_whitespace().nth(1)?.parse().ok()
        });
        if let Some(parent) = parent {
            families.entry(parent).or_default().push(id);
        }
    }
    families
}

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
        assert!(git_limit().unwrap() >= MIN_LIMIT);
        assert_eq!((at_once(1), at_once(8)), (1, 8));
        assert!(at_once(usize::MAX) >= 8);
    }

    #[test]
    fn who_gives_way() {
        use Whose::{Account, Anonymous, Keel};
        let stop = |running: &[(Whose, u64)], most| {
            let mut running: Vec<_> = running.iter().enumerate().map(|(i, (whose, bytes))| (i as u64, *whose, *bytes)).collect();
            let stop = too_much(&mut running, most);
            assert!(running.iter().all(|(id, ..)| !stop.contains(id)));
            stop
        };
        assert_eq!(stop(&[], 0), []);
        assert_eq!(stop(&[(Keel, 50), (Anonymous, 50)], 100), []);
        // Whoever has the most, though somebody else's is larger, and of
        // theirs the largest.
        let running = [(Account(1), 40), (Account(2), 20), (Account(2), 30), (Account(2), 10), (Keel, 5)];
        assert_eq!(stop(&running, 104), [2]);
        // Then account 1 has the most, and so on.
        assert_eq!(stop(&running, 74), [2, 0]);
        assert_eq!(stop(&running, 34), [2, 0, 1]);
        assert_eq!(stop(&running, 0).len(), 5);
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

    /// A shell that starts git, which holds `bytes` in memory and waits for
    /// more.
    #[cfg(target_os = "linux")]
    fn holding(bytes: usize) -> std::process::Child {
        use std::io::Write;
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exec 3<&0; git hash-object --stdin <&3 >/dev/null; true"])
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(&vec![1; bytes]).unwrap();
        child
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn counts_what_git_starts() {
        let mut child = holding(30 << 20);
        let ids = children(child.id());
        assert_eq!(ids.len(), 1);
        assert_eq!(find_families().get(&child.id()), Some(&ids));
        // The shell itself has next to nothing.
        assert!(private_memory(child.id()) < 5 << 20);
        for families in [None, Some(find_families())] {
            let bytes = memory_of(child.id(), families.as_ref());
            assert!((29 << 20..100 << 20).contains(&bytes), "{bytes}");
        }
        crate::kill_group(child.id());
        child.wait().unwrap();
        assert_eq!(memory_of(child.id(), None), 0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn stops_the_largest() {
        let watch = Arc::new(Watch::new(100 << 20));
        let (mut small, mut large) = (holding(20 << 20), holding(60 << 20));
        let watched_small = watch.add(small.id(), Whose::Account(1));
        let watched_large = watch.add(large.id(), Whose::Account(2));
        std::thread::sleep(Duration::from_millis(600));
        assert!(!watched_small.stopped().is() && !watched_large.stopped().is());
        // Another one of account 1: together, they are too much, and account
        // 2 has the most.
        let mut other = holding(35 << 20);
        let watched_other = watch.add(other.id(), Whose::Account(1));
        assert!(!large.wait().unwrap().success());
        assert!(watched_large.stopped().is());
        drop(watched_large);
        std::thread::sleep(Duration::from_millis(600));
        assert!(!watched_small.stopped().is() && !watched_other.stopped().is());
        assert!(small.try_wait().unwrap().is_none() && other.try_wait().unwrap().is_none());
        for child in [&mut small, &mut other] {
            crate::kill_group(child.id());
            child.wait().unwrap();
        }
        drop((watched_small, watched_other));
        assert!(watch.lock().running.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn stops_all_when_keel_ends() {
        let watch = Arc::new(Watch::new(u64::MAX));
        let (mut clone, mut own) = (holding(10), holding(10));
        let watched = (watch.add(clone.id(), Whose::Account(1)), watch.add(own.id(), Whose::Keel));
        watch.stop(|whose| whose != Whose::Keel);
        assert!(!clone.wait().unwrap().success());
        let mut late = holding(10);
        let watched_late = watch.add(late.id(), Whose::Anonymous);
        assert!(!late.wait().unwrap().success());
        assert!(own.try_wait().unwrap().is_none());
        watch.stop(|_| true);
        assert!(!own.wait().unwrap().success());
        // That's not for lack of memory.
        assert!(!watched.0.stopped().is() && !watched_late.stopped().is());
    }
}
