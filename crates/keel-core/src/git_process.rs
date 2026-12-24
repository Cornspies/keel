//! git running for a client: a clone, a fetch, a push or a download.

use std::process::{ExitStatus, Stdio};

use keel_git::{Stopped, Watched, Whose};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

/// A running git command, with everything it starts: it leads a process
/// group of its own, which is stopped as a whole. That happens when this is
/// dropped, too: of a clone nobody waits for any more, `git pack-objects`,
/// which does most of the work, would go on otherwise. It's also stopped if
/// there isn't enough memory for all git that runs (see
/// [`keel_git::watch`]).
pub struct GitProcess {
    /// `None` once it ended.
    child: Option<Child>,
    leader: u32,
    /// Until it ended.
    watched: Option<Watched>,
    out_of_memory: Stopped,
}

/// A [`GitProcess`]'s ends of its pipes.
pub struct GitPipes {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

impl GitProcess {
    /// Starts `command`, with pipes for its input and output.
    pub fn start(mut command: std::process::Command, whose: Whose) -> std::io::Result<(Self, GitPipes)> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = Command::from(command).spawn()?;
        let leader = child.id().unwrap_or(0);
        let watched = keel_git::watch(leader, whose);
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let process = Self { child: Some(child), leader, out_of_memory: watched.stopped().clone(), watched: Some(watched) };
        match pipes {
            (Some(stdin), Some(stdout), Some(stderr)) => Ok((process, GitPipes { stdin, stdout, stderr })),
            _ => Err(std::io::Error::other("git's input and output aren't piped")),
        }
    }

    /// Whether git was stopped because there wasn't enough memory for it.
    pub fn ran_out_of_memory(&self) -> bool {
        self.out_of_memory.is()
    }

    /// Waits until git has ended by itself, and stops what it may have left
    /// running. (Not waiting to the end is fine: call it again.)
    pub async fn ended(&mut self) -> std::io::Result<ExitStatus> {
        let Some(child) = &mut self.child else { return Err(std::io::Error::other("git ended already")) };
        let status = child.wait().await;
        self.child = None;
        self.watched = None;
        keel_git::kill_group(self.leader);
        status
    }

    /// Stops git, unless it ended already, and waits until it's gone.
    pub async fn stop(&mut self) {
        if let Some(child) = &mut self.child {
            stop(child, self.leader).await;
            self.child = None;
            self.watched = None;
        }
    }
}

/// Asks the group to stop first, as git then removes its lock files.
async fn stop(child: &mut Child, leader: u32) {
    keel_git::stop_group(leader);
    let ended = tokio::time::timeout(keel_git::STOP_GRACE, child.wait()).await.is_ok();
    keel_git::kill_group(leader);
    if !ended {
        let _ = child.kill().await;
    }
}

impl Drop for GitProcess {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let (leader, watched) = (self.leader, self.watched.take());
        keel_git::stop_group(leader);
        // Make sure of it, without holding anyone up.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                stop(&mut child, leader).await;
                drop(watched);
            });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, BufReader};

    /// Starts a shell that starts `child` in the background and says its
    /// process id.
    async fn start(child: &str) -> (GitProcess, GitPipes, i32) {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", &format!("{child} & echo $!; wait")]);
        let (process, mut pipes) = GitProcess::start(cmd, Whose::Anonymous).unwrap();
        let mut line = String::new();
        BufReader::new(&mut pipes.stdout).read_line(&mut line).await.unwrap();
        (process, pipes, line.trim().parse().unwrap())
    }

    /// Whether process `id` is gone (or dead and waiting for its parent) in
    /// a moment.
    async fn gone(id: i32) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            let dead = std::fs::read_to_string(format!("/proc/{id}/stat")).is_ok_and(|s| s.contains(") Z "));
            // SAFETY: signal 0 only asks whether the process exists.
            if dead || unsafe { libc::kill(id, 0) } != 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn stops_everything_it_started() {
        // Stopped, dropped, and one that doesn't listen to being asked.
        let (mut process, _pipes, child) = start("sleep 60").await;
        process.stop().await;
        assert!(gone(child).await);
        assert!(process.ended().await.is_err(), "ended already");
        let (process, _pipes, child) = start("sleep 60").await;
        drop(process);
        assert!(gone(child).await);
        let (mut process, _pipes, child) = start("sh -c 'trap \"\" TERM; while :; do sleep 0.1; done'").await;
        process.stop().await;
        assert!(gone(child).await);
        // What's left once it ended by itself.
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 60 >/dev/null 2>&1 & echo $!"]);
        let (mut process, mut pipes) = GitProcess::start(cmd, Whose::Anonymous).unwrap();
        let mut line = String::new();
        BufReader::new(&mut pipes.stdout).read_line(&mut line).await.unwrap();
        assert!(process.ended().await.unwrap().success());
        assert!(gone(line.trim().parse().unwrap()).await);
    }
}
