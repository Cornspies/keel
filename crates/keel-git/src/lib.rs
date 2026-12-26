//! Git access for keel.
//!
//! Reading (trees, blobs, history, diffs) goes through libgit2. Everything on
//! the wire (clone, fetch, push) is delegated to the real `git` binary, which
//! is battle-tested and implements every protocol detail and optimisation
//! (bitmaps, commit-graph, partial clone, protocol v2).

mod archive;
mod blame;
mod compare;
mod diff;
mod edit;
mod files;
mod incoming;
mod last_commits;
mod lfs;
mod lines;
mod memory;
mod merge;
mod mirror;
mod push;
mod read;
mod refs;
mod signed;
mod stats;
mod store;
mod transport;
mod trees;

pub use archive::{ArchiveFormat, archive_command};
pub use diff::{CommitDiff, DiffLine, DiffLineKind, DiffStatus, FileDiff, Hunk};
pub use read::{
    Blob, BlobInfo, CommitDetail, CommitSummary, EntryKind, GitRepo, RefInfo, Resolved,
    Signature, TreeEntry,
};
pub use edit::{FileChange, replace_line};
pub use files::{FileChanges, FileRef, MAX_FILES, cat_blob_command};
pub use incoming::{check_objects, copy_commits};
pub use last_commits::{Effort, LastCommits, NEARBY};
pub use lfs::parse_lfs_pointer;
pub use lines::LineMap;
pub use memory::{Stopped, Watched, Whose, at_once, stop_running, total_memory, watch};
pub use merge::{Conflicts, Identity, MAX_MERGE_BASES, MergeStyle, Mergeability, Range, Signer, Squashed};
pub use blame::{Blame, BlameCommit, BlameHunk, IGNORE_REVS_FILE};
pub use mirror::{Fetching, Remote, import_fetch, ls_remote, mirror_fetch, mirror_push, remove_leftover_fetch};
pub use push::{Pushed, RefChange, Refs, ref_changes};
pub use refs::{MAX_REFS, RefNames};
pub use signed::{MAX_SIGNATURE_BYTES, SignedCommit};
pub use stats::CommitStamp;
pub use store::{
    Repacked, SETTLED, backup, clean_up, create_bare, delete_unused_soon, deleting_unused_since, fork, is_unfinished,
    pack_refs_if_due, repack_if_due, run_maintenance,
};
pub use transport::{Service, git_command};
pub use trees::MAX_DEPTH;

pub use git2::Oid;

/// `git`, with the environment every command keel runs uses:
/// - replace refs (`refs/replace/*`) are ignored, as libgit2 ignores them,
///   so merges, archives and ancestry checks see the same commits as diffs,
///   file views and signature checks;
/// - no system or user configuration applies, only the repository's.
pub fn command() -> std::process::Command {
    let mut cmd = git();
    standard_env(&mut cmd);
    cmd
}

/// `git`, which keeps up to 16 MiB of what it unpacked, to read what's
/// stored as a difference to that, instead of 96 MiB. For clones of the
/// newest commits that and [`ONE_ARENA`] take two thirds less memory, and
/// for packing 40 % less, in the same time.
pub(crate) fn git() -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["-c", "core.deltaBaseCacheLimit=16m"]);
    cmd
}

/// With this in its environment, git's threads share the memory that they
/// free. By default each keeps its own (in glibc).
pub(crate) const ONE_ARENA: (&str, &str) = ("MALLOC_ARENA_MAX", "1");

/// Sets [`command`]'s environment on `cmd`, e.g. after `env_clear`.
pub(crate) fn standard_env(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd.env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env(ONE_ARENA.0, ONE_ARENA.1)
}

/// Output captured by [`run_bounded`].
pub(crate) struct BoundedOutput {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

/// How long git gets to clean up after itself once it's asked to stop.
pub const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Asks the process group that process `leader` leads to stop: it and
/// everything it started. git then removes its lock files first, which
/// would otherwise keep what they lock (a branch, say) from ever changing
/// again. Follow it with [`kill_group`] after [`STOP_GRACE`].
pub fn stop_group(leader: u32) {
    #[cfg(unix)]
    signal_group(leader, libc::SIGTERM);
    #[cfg(not(unix))]
    let _ = leader;
}

/// Kills the process group that process `leader` leads, for what's left of
/// it. Only before `leader` was waited for, or right after: its id can be
/// another process's later.
pub fn kill_group(leader: u32) {
    #[cfg(unix)]
    signal_group(leader, libc::SIGKILL);
    #[cfg(not(unix))]
    let _ = leader;
}

#[cfg(unix)]
fn signal_group(leader: u32, signal: libc::c_int) {
    // 0 and 1 would be keel's own group and every process there is.
    if let Ok(group) = libc::pid_t::try_from(leader)
        && group > 1
    {
        // SAFETY: takes two numbers and accesses no memory.
        unsafe { libc::kill(-group, signal) };
    }
}

/// Stops a child process (and its process group on Unix) if dropped early.
pub(crate) struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    pub(crate) fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }

    pub(crate) fn kill(&mut self) {
        if let Some(mut child) = self.0.take() {
            stop_child(&mut child);
        }
    }

    /// Waits for the child to end by itself, as it does once everything it
    /// had to write is read, and stops what it may have left running.
    pub(crate) fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let mut child = self.0.take().ok_or(std::io::ErrorKind::NotFound)?;
        let status = child.wait();
        kill_group(child.id());
        status
    }

    /// The status of the child, if it ended by itself. What it may have left
    /// running is stopped then: a `git remote-http`, say, goes on for as
    /// long as the server it talks to likes, and holds git's output open.
    pub(crate) fn ended(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let Some(child) = self.0.as_mut() else { return Ok(None) };
        let status = child.try_wait()?;
        if status.is_some() {
            kill_group(child.id());
            self.0.take();
        }
        Ok(status)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

fn stop_child(child: &mut std::process::Child) {
    let leader = child.id();
    stop_group(leader);
    let deadline = std::time::Instant::now() + STOP_GRACE;
    let mut pause = std::time::Duration::from_micros(100);
    while cfg!(unix) && matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
        std::thread::sleep(pause);
        pause = (pause * 2).min(std::time::Duration::from_millis(10));
    }
    kill_group(leader);
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn read_capped_bytes(mut reader: impl std::io::Read, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < max {
                    let take = n.min(max - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    out
}

/// What a command writes, for as long as there's time: after that, reading
/// fails, also if the command writes nothing.
pub(crate) struct Timed {
    parts: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    part: std::io::Cursor<Vec<u8>>,
    until: std::time::Instant,
}

impl Timed {
    pub(crate) fn new(mut from: impl std::io::Read + Send + 'static, until: std::time::Instant) -> Self {
        let (send, parts) = std::sync::mpsc::sync_channel(4);
        // Ends with the command, or once nobody reads what it writes.
        std::thread::spawn(move || {
            loop {
                let mut part = vec![0; 64 << 10];
                let read = from.read(&mut part).map(|len| {
                    part.truncate(len);
                    part
                });
                let last = !matches!(&read, Ok(part) if !part.is_empty());
                if send.send(read).is_err() || last {
                    return;
                }
            }
        });
        Self { parts, part: std::io::Cursor::default(), until }
    }
}

impl std::io::Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::sync::mpsc::RecvTimeoutError;
        let len = self.part.read(buf)?;
        if len > 0 {
            return Ok(len);
        }
        let left = self.until.saturating_duration_since(std::time::Instant::now());
        self.part = match self.parts.recv_timeout(left) {
            Ok(part) if !left.is_zero() => std::io::Cursor::new(part?),
            Ok(_) | Err(RecvTimeoutError::Timeout) => return Err(std::io::ErrorKind::TimedOut.into()),
            Err(RecvTimeoutError::Disconnected) => return Ok(0),
        };
        self.part.read(buf)
    }
}

/// Runs `cmd` with a timeout, process-group cleanup on drop/timeout, and
/// bounded stdout/stderr buffering.
pub(crate) fn run_bounded(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<BoundedOutput> {
    run_watched(cmd, Vec::new(), timeout, max_stdout, max_stderr, || Ok(()))
}

/// Like [`run_bounded`], with `input` as its stdin, and only for as long as
/// `check`, which is asked about ten times a second, returns no error.
pub(crate) fn run_watched(
    cmd: &mut std::process::Command,
    input: Vec<u8>,
    timeout: std::time::Duration,
    max_stdout: usize,
    max_stderr: usize,
    mut check: impl FnMut() -> Result<()>,
) -> Result<BoundedOutput> {
    use std::process::Stdio;
    if timeout.is_zero() {
        return Err(Error::TimedOut);
    }
    cmd.stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let watched = watch(child.id(), Whose::Keel);
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let mut guard = ChildGuard::new(child);
    let deadline = std::time::Instant::now() + timeout;
    let in_handle = stdin.map(|mut stdin| {
        // Fails if git ends before reading it all; its status says why.
        std::thread::spawn(move || drop(std::io::Write::write_all(&mut stdin, &input)))
    });
    let (written, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || written.send(read_capped_bytes(stdout, max_stdout)));
    let err_handle = std::thread::spawn(move || read_capped_bytes(stderr, max_stderr));
    let mut stdout = None;
    let mut pause = std::time::Duration::from_micros(50);
    let mut checked = std::time::Instant::now();
    let ended = loop {
        if let Some(status) = guard.ended()? {
            break Ok(status);
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break Err(Error::TimedOut);
        }
        if checked.elapsed() > std::time::Duration::from_millis(100) {
            checked = std::time::Instant::now();
            if let Err(e) = check() {
                break Err(e);
            }
        }
        if stdout.is_none() {
            // It usually ends as soon as it has written everything.
            stdout = output.recv_timeout(left.min(std::time::Duration::from_millis(50))).ok();
        } else {
            std::thread::sleep(pause);
            pause = (pause * 2).min(std::time::Duration::from_millis(25));
        }
    };
    // Whatever is left of it, so that the threads end.
    guard.kill();
    let short_of_memory = watched.stopped().is();
    drop(watched);
    if let Some(handle) = in_handle {
        let _ = handle.join();
    }
    let stdout = stdout.or_else(|| output.recv().ok()).unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    match ended? {
        status if short_of_memory && !status.success() => Err(Error::NoMemory),
        status => Ok(BoundedOutput { status, stdout, stderr }),
    }
}

/// Whether `name` can be a branch name.
pub fn valid_branch_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && name.len() <= 200 && valid_ref_name(&format!("refs/heads/{name}"))
}

/// Whether `name` is a valid full ref name, like `refs/tags/v1.0`.
pub fn valid_ref_name(name: &str) -> bool {
    git2::Reference::is_valid_name(name)
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Git(#[from] git2::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
    /// git took longer than it's given.
    #[error("git command timed out")]
    TimedOut,
    /// git was stopped because there wasn't enough memory for it (see
    /// [`watch`]). It may work later.
    #[error("the server is short of memory at the moment")]
    NoMemory,
    /// Why commits can't be rebased (conflicts, merge commits); fine to
    /// show.
    #[error("{0}")]
    Rebase(String),
    /// Two branches can't be merged without somebody's help.
    #[error("the branches have conflicts")]
    Conflicts,
    /// A branch isn't where it was expected any more: somebody pushed.
    #[error("the branch has changed meanwhile")]
    Moved,
    /// Something is too large to be read, or to be copied where there's no
    /// room for it; fine to show.
    #[error("{0}")]
    TooLarge(String),
    /// Why something can't come into a repository: a file keel was to
    /// commit that git refuses in a push (an unsafe `.gitmodules`, say), or
    /// see [`check_objects`]; fine to show.
    #[error("{0}")]
    Refused(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// Nobody waits for what git started and left behind.
    #[test]
    fn left_running() {
        let began = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo $!; echo why >&2; exit 3"]);
        let out = super::run_bounded(&mut cmd, Duration::from_secs(20), 1000, 1000).unwrap();
        assert_eq!((out.status.code(), out.stderr.as_slice()), (Some(3), b"why\n".as_slice()));
        let left: i32 = String::from_utf8(out.stdout).unwrap().trim().parse().unwrap();

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & exit 0"]).stdout(std::process::Stdio::piped());
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().unwrap();
        let output = child.stdout.take().unwrap();
        assert!(super::ChildGuard::new(child).wait().unwrap().success());
        assert_eq!(super::read_capped_bytes(output, 10), b"");
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());

        // Whoever takes over orphans may take a moment to notice.
        // SAFETY: takes two numbers and accesses no memory.
        while unsafe { libc::kill(left, 0) } == 0 && !is_over(left) {
            assert!(began.elapsed() < Duration::from_secs(20), "it still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether a process only waits for somebody to take note of its end.
    fn is_over(id: i32) -> bool {
        let stat = std::fs::read_to_string(format!("/proc/{id}/stat")).unwrap_or_default();
        stat.rsplit(") ").next().is_some_and(|state| state.starts_with('Z'))
    }
}
