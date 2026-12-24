//! What git prints for a client, as it comes: for clones, fetches, pushes
//! and archives.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use futures_util::{FutureExt, Stream, StreamExt};
use keel_core::{GitPipes, GitProcess};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio_util::io::ReaderStream;

use crate::turns::{Progress, Stop, Turn};

/// How much of git's errors goes into the log.
const MAX_STDERR: usize = 256 * 1024;

/// How git ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Fine,
    /// With an error, which is in the log.
    Failed,
    Stopped(Stop),
}

/// What git runs for.
pub(crate) struct Job {
    pub turn: Turn,
    /// How its client keeps up (see [`Turn::progress`]).
    pub progress: Arc<Progress>,
    /// A push: see [`Output`].
    pub push: bool,
    /// For the log: which command, and for which repository.
    pub what: &'static str,
    pub repo: i64,
}

/// git with a turn, running for a client.
pub(crate) struct Running {
    git: GitProcess,
    stderr: ChildStderr,
    job: Job,
    writer: Option<AbortHandle>,
    ended: oneshot::Sender<Ended>,
}

impl Running {
    /// Starts `command`. [`Running::finish`] has to see it through.
    pub(crate) fn start(command: std::process::Command, job: Job) -> std::io::Result<(Self, ChildStdin, Output)> {
        let (git, GitPipes { stdin, stdout, stderr }) = GitProcess::start(command, job.turn.whose())?;
        let (ended, how) = oneshot::channel();
        let output = Output {
            stdout: Some(ReaderStream::with_capacity(stdout, crate::repo::STREAM_CHUNK)),
            push: job.push,
            progress: job.progress.clone(),
            ended: Err(how),
        };
        Ok((Self { git, stderr, job, writer: None, ended }, stdin, output))
    }

    /// If git has to be stopped, `writer` is too, which writes its input:
    /// what's still to come of that goes unread.
    pub(crate) fn written_by(&mut self, writer: AbortHandle) {
        self.writer = Some(writer);
    }

    /// Waits until git has ended, and stops it if its turn is over before
    /// (see [`Turn::over`]). Returns the turn.
    pub(crate) async fn finish(self) -> Turn {
        let Self { mut git, stderr, job: Job { mut turn, progress, what, repo, .. }, writer, ended } = self;
        let mut said = Vec::new();
        // git's own end also ends what it left running, which could go on
        // writing to stderr.
        let run = async { tokio::join!(git.ended(), read_start(stderr, &mut said)).0 };
        let status = tokio::select! {
            biased;
            status = run => Ok(status),
            why = turn.over(&progress) => Err(why),
        };
        let how = match status {
            Ok(Ok(status)) if status.success() => Ended::Fine,
            Ok(_) if git.ran_out_of_memory() => Ended::Stopped(Stop::NoMemory),
            Ok(Ok(status)) => {
                tracing::warn!(repo, "{what} exited with {status}: {}", String::from_utf8_lossy(&said).trim());
                Ended::Failed
            }
            Ok(Err(e)) => {
                tracing::error!("waiting for git: {e}");
                Ended::Failed
            }
            Err(why) => Ended::Stopped(why),
        };
        if let Ended::Stopped(why) = how {
            if let Some(writer) = writer {
                writer.abort();
            }
            git.stop().await;
            tracing::info!(repo, "{what} stopped: {why}");
        }
        let _ = ended.send(how);
        turn
    }
}

/// Reads all of `from`, and keeps the start.
async fn read_start(mut from: impl AsyncRead + Unpin, start: &mut Vec<u8>) {
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        start.extend_from_slice(&buf[..n.min(MAX_STDERR - start.len())]);
    }
}

/// What git prints, as it comes. It ends when git has: see
/// [`Output::ended`].
///
/// If nobody waits for it any more before it's all there (the client left,
/// or got another answer), git is stopped, as it would go on with packing
/// the objects for a clone. But a push may have taken effect, with git about
/// to say so: it can finish, and what it says is read to the end, or git
/// would die trying to.
pub(crate) struct Output {
    /// `None` once it's all there.
    stdout: Option<ReaderStream<ChildStdout>>,
    push: bool,
    progress: Arc<Progress>,
    ended: Result<Ended, oneshot::Receiver<Ended>>,
}

impl Output {
    /// How git ended, once there's no more output.
    pub(crate) fn ended(&self) -> Option<Ended> {
        self.ended.as_ref().ok().copied()
    }
}

impl Stream for Output {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(stdout) = &mut self.stdout {
            let next = ready!(stdout.poll_next_unpin(cx));
            if !matches!(next, Some(Ok(_))) {
                self.stdout = None;
            }
            if next.is_some() {
                return Poll::Ready(next);
            }
        }
        if let Err(how) = &mut self.ended {
            self.ended = Ok(ready!(how.poll_unpin(cx)).unwrap_or(Ended::Failed));
        }
        Poll::Ready(None)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let Some(mut stdout) = self.stdout.take() else { return };
        self.progress.left(self.push);
        if self.push && let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { while let Some(Ok(_)) = stdout.next().await {} });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::turns::{Limits, Turns};
    use std::time::{Duration, Instant};

    const LIMITS: Limits = Limits {
        all: 1,
        anonymous: 1,
        per_account: 1,
        wait: Duration::from_secs(10),
        slow_rate: 1024,
        idle: Duration::from_millis(300),
        lead: 1,
        unread: Duration::from_secs(600),
        longest: Duration::from_millis(1500),
    };

    /// Runs `script` in place of git, for `push` or not.
    async fn run(turns: &Turns, script: &str, push: bool) -> (Output, tokio::task::JoinHandle<Turn>) {
        let turn = turns.turn(None).await.unwrap();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", script]);
        let job = Job { progress: turn.progress(), turn, push, what: "sh", repo: 0 };
        let (running, _stdin, output) = Running::start(command, job).unwrap();
        (output, tokio::spawn(running.finish()))
    }

    async fn read(output: &mut Output) -> String {
        let mut text = Vec::new();
        while let Some(chunk) = output.next().await {
            text.extend_from_slice(&chunk.unwrap());
        }
        String::from_utf8(text).unwrap()
    }

    #[tokio::test]
    async fn says_how_it_ended() {
        let turns = Turns::new(LIMITS);
        for (script, text, how) in [
            ("printf whole", "whole", Ended::Fine),
            ("printf part; echo oops >&2; exit 3", "part", Ended::Failed),
            // What it leaves running goes when it ends.
            ("printf whole; sleep 60 >/dev/null & exit 0", "whole", Ended::Fine),
            ("printf whole; sleep 60 & exit 0", "whole", Ended::Fine),
            ("printf part; sleep 60", "part", Ended::Stopped(Stop::TooLong)),
        ] {
            let started = Instant::now();
            let (mut output, _) = run(&turns, script, false).await;
            assert_eq!(output.ended(), None);
            assert_eq!(read(&mut output).await, text, "{script}");
            assert_eq!(output.ended(), Some(how), "{script}");
            assert!(started.elapsed() < Duration::from_secs(10), "{script}");
        }
    }

    #[tokio::test]
    async fn goes_on_without_a_client_only_for_a_push() {
        let turns = Turns::new(Limits { longest: Duration::from_secs(60), ..LIMITS });
        // More than fits into a pipe, so that it ends only if it's read.
        let script = "head -c 1000000 /dev/zero; sleep 1; exit 7";
        for (push, least) in [(true, Duration::from_secs(1)), (false, Duration::ZERO)] {
            let started = Instant::now();
            let (output, finished) = run(&turns, script, push).await;
            drop(output);
            finished.await.unwrap();
            assert!(started.elapsed() >= least && started.elapsed() < Duration::from_secs(20), "{push}");
        }
    }
}
