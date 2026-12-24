//! Downloading a branch, tag or commit as `.tar.gz` or `.zip`, streamed
//! from `git archive`.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Version, header};
use axum::response::IntoResponse;
use futures_util::StreamExt;
use keel_git::{ArchiveFormat, Oid, archive_command};
use tokio_util::io::ReaderStream;

use crate::error::AppResult;
use crate::repo::{load, with_git};
use crate::session::Viewer;
use crate::{AppError, AppState};

/// Archives built at the same time; more wait their turn.
pub(crate) const CONCURRENT_ARCHIVES: usize = 4;
/// How long a download may make no progress before git is stopped: a
/// client that stops reading would otherwise keep its turn for good. One
/// that keeps reading may take as long as it needs (a large archive over a
/// slow link): a limit on that would cut such downloads off, and wouldn't
/// stop anyone holding the turns on purpose, since they could ask again.
///
/// Progress only shows once the socket has room for more, which the kernel
/// reports only after a third of its send buffer drained: around a
/// megabyte, also on loopback to a same-host proxy. A steady download looks
/// idle until the client took that much, so this must be long enough for a
/// slow one to: ten minutes keeps clients reading 4 KB/s or more going.
const STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const MAX_ARCHIVE_STDERR: usize = 64 * 1024;

/// A name usable in a file name: `feature/x` becomes `feature-x`.
fn file_label(rev: &str) -> String {
    rev.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect()
}

/// How long caches may keep the archive of `rev`.
fn cache_control(private: bool, rev: &str, commit: Oid, version: Version) -> &'static str {
    match (private, rev == commit.to_string()) {
        // Over HTTP/1.0 the body ends with the connection, so a download
        // git didn't finish (see `stream`) can't be told from a whole one.
        _ if version < Version::HTTP_11 => "no-store",
        // A full commit hash pins the content forever.
        (false, true) => "public, max-age=31536000, immutable",
        (false, false) => "public, no-cache",
        (true, _) => "private, no-cache",
    }
}

/// `/<owner>/<repo>/archive/<rev>.tar.gz` and `.zip`.
pub async fn download(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, rest)): Path<(String, String, String)>,
    version: Version,
    headers: HeaderMap,
) -> AppResult {
    let (repo, _) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let (rev, format) = ArchiveFormat::split(&rest).ok_or(AppError::NotFound)?;
    let r = rev.to_owned();
    let commit = with_git(&state, &repo, move |g| Ok(g.resolve_rev(&r))).await?.ok_or(AppError::NotFound)?;
    let etag = format!("\"{commit}-{}\"", format.extension());
    let cache = cache_control(repo.is_private, rev, commit, version);
    if headers.get(header::IF_NONE_MATCH).is_some_and(|v| v.as_bytes() == etag.as_bytes()) {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response());
    }

    // Such an archive would never end.
    if !with_git(&state, &repo, move |g| Ok(g.can_list(commit)?)).await? {
        return Err(AppError::TooLarge("There are too many files for an archive. Clone the repository instead.".into()));
    }

    let base = format!("{}-{}", repo.name, file_label(rev));
    let permit = state.archives.clone().acquire_owned().await.map_err(|e| AppError::Internal(e.into()))?;
    let cmd = archive_command(&state.core.repo_path(&repo), commit, format, &base);
    let mut res = Body::from_stream(stream(cmd, permit, repo.id, STALL_LIMIT)?).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(format.content_type()));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{base}.{}\"", format.extension())) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::ETAG, HeaderValue::from_str(&etag).expect("hex"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    Ok(res)
}

/// Runs `cmd` (`git archive`, its stdout and stderr piped) and streams its
/// output, holding `permit` until git is done. git is stopped once nothing
/// was taken from the stream for `stall_limit`.
///
/// git's output ends alike whether it finished, failed or was stopped, so
/// the stream only ends once git exited successfully, and fails otherwise.
/// hyper then closes the connection without the response's last chunk:
/// clients and caches see the download broke off, instead of taking part
/// of an archive for all of it.
fn stream(
    cmd: std::process::Command,
    permit: tokio::sync::OwnedSemaphorePermit,
    repo_id: i64,
    stall_limit: std::time::Duration,
) -> std::io::Result<impl futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Send + 'static> {
    let mut child = tokio::process::Command::from(cmd).kill_on_drop(true).spawn()?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(std::io::Error::other("git archive: no output"));
    };
    // When (milliseconds after the start) some of it was last taken.
    let started = std::time::Instant::now();
    let progress = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let watched = progress.clone();
    let git = tokio::spawn(async move {
        let _permit = permit; // held until git is done
        let mut err_buf = Vec::new();
        let read_stderr = async {
            let mut buf = [0u8; 4096];
            loop {
                match tokio::io::AsyncReadExt::read(&mut stderr, &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if err_buf.len() < MAX_ARCHIVE_STDERR {
                            let take = n.min(MAX_ARCHIVE_STDERR - err_buf.len());
                            err_buf.extend_from_slice(&buf[..take]);
                        }
                    }
                }
            }
        };
        let stalled = async {
            loop {
                tokio::time::sleep(stall_limit / 12).await;
                let idle = (started.elapsed().as_millis() as u64).saturating_sub(watched.load(std::sync::atomic::Ordering::Relaxed));
                if idle > stall_limit.as_millis() as u64 {
                    break;
                }
            }
        };
        let stopped = tokio::select! {
            () = read_stderr => false,
            () = stalled => {
                let _ = child.start_kill();
                true
            }
        };
        match child.wait().await {
            // Finished, even if it was being stopped just then.
            Ok(s) if s.success() => Ok(()),
            _ if stopped => {
                tracing::info!(repo = repo_id, "git archive stopped: the download stalled");
                Err(std::io::Error::other("git archive stopped: the download stalled"))
            }
            Ok(s) => {
                tracing::warn!(repo = repo_id, "git archive: {}", String::from_utf8_lossy(&err_buf).trim());
                Err(std::io::Error::other(format!("git archive failed: {s}")))
            }
            Err(e) => {
                tracing::warn!(repo = repo_id, "git archive: {e}");
                Err(e)
            }
        }
    });
    // After the output, how git ended: nothing more if it finished.
    let end = futures_util::stream::once(git).filter_map(|ended| async move {
        match ended {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(Err(e)),
            Err(e) => Some(Err(std::io::Error::other(e))),
        }
    });
    Ok(ReaderStream::with_capacity(stdout, crate::repo::STREAM_CHUNK)
        .inspect(move |_| progress.store(started.elapsed().as_millis() as u64, std::sync::atomic::Ordering::Relaxed))
        .chain(end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Semaphore;

    #[test]
    fn labels() {
        assert_eq!(file_label("feature/x"), "feature-x");
        assert_eq!(file_label("v1.0"), "v1.0");
        assert_eq!(file_label("a\"b"), "a-b");
    }

    #[test]
    fn caching() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let id = Oid::from_str(commit).unwrap();
        assert_eq!(cache_control(false, commit, id, Version::HTTP_11), "public, max-age=31536000, immutable");
        assert_eq!(cache_control(false, "main", id, Version::HTTP_11), "public, no-cache");
        // A branch can be called that, too, and move.
        assert_eq!(cache_control(false, &"a".repeat(40), id, Version::HTTP_11), "public, no-cache");
        assert_eq!(cache_control(true, commit, id, Version::HTTP_11), "private, no-cache");
        assert_eq!(cache_control(false, commit, id, Version::HTTP_10), "no-store");
        assert_eq!(cache_control(true, "main", id, Version::HTTP_10), "no-store");
    }

    /// A shell command in place of `git archive`, its output piped alike.
    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(script).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd
    }

    async fn turn(slots: &Arc<Semaphore>) -> tokio::sync::OwnedSemaphorePermit {
        slots.clone().acquire_owned().await.unwrap()
    }

    /// The data a stream yields, and the error it ends with, if any.
    async fn read_all(s: impl futures_util::Stream<Item = std::io::Result<bytes::Bytes>>) -> (Vec<u8>, Option<std::io::Error>) {
        let mut s = std::pin::pin!(s);
        let mut data = Vec::new();
        while let Some(chunk) = s.next().await {
            match chunk {
                Ok(c) => data.extend_from_slice(&c),
                Err(e) => return (data, Some(e)),
            }
        }
        (data, None)
    }

    #[tokio::test]
    async fn failures_end_in_an_error() {
        let slots = Arc::new(Semaphore::new(1));
        let (data, error) = read_all(stream(sh("printf whole"), turn(&slots).await, 0, STALL_LIMIT).unwrap()).await;
        assert_eq!(data, b"whole");
        assert!(error.is_none(), "{error:?}");

        // git's output ends the same way when it fails; the stream mustn't.
        let failed = stream(sh("printf partial; echo oops >&2; exit 3"), turn(&slots).await, 0, STALL_LIMIT).unwrap();
        let (data, error) = read_all(failed).await;
        assert_eq!(data, b"partial");
        assert!(error.is_some(), "a failed archive ended like a whole one");
    }

    #[tokio::test]
    async fn stalled_downloads_stop_with_an_error() {
        let slots = Arc::new(Semaphore::new(1));
        let limit = Duration::from_millis(100);
        let mut s = std::pin::pin!(stream(sh("exec yes"), turn(&slots).await, 0, limit).unwrap());
        assert!(s.next().await.unwrap().is_ok());
        // The client stops reading: git is stopped, which frees its turn.
        assert!(tokio::time::timeout(Duration::from_secs(10), turn(&slots)).await.is_ok(), "git wasn't stopped");
        // What git wrote before is still sent, then the download fails.
        let (_, error) = read_all(s).await;
        assert!(error.is_some(), "a stopped archive ended like a whole one");
    }

    #[tokio::test]
    async fn finished_downloads_end_whole_even_if_stopped() {
        let slots = Arc::new(Semaphore::new(1));
        // git exits at once, but what it leaves running keeps stderr open, so
        // it's stopped after it finished; what it sent is still all of it.
        let script = "printf whole; sleep 5 >/dev/null & exit 0";
        let started = Instant::now();
        let s = stream(sh(script), turn(&slots).await, 0, Duration::from_millis(250)).unwrap();
        let (data, error) = read_all(s).await;
        assert!(started.elapsed() < Duration::from_secs(5), "git wasn't stopped");
        assert_eq!(data, b"whole");
        assert!(error.is_none(), "a finished archive was broken off: {error:?}");
    }

    #[tokio::test]
    async fn slow_downloads_finish() {
        let slots = Arc::new(Semaphore::new(1));
        let limit = Duration::from_millis(250);
        let size = 3 << 20;
        let s = stream(sh(&format!("head -c {size} /dev/zero")), turn(&slots).await, 0, limit).unwrap();
        // At least 48 reads of at most 64 KiB, 10 ms apart: twice the limit
        // in all, but never waiting long.
        let started = Instant::now();
        let slow = s.then(|chunk| async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            chunk
        });
        let (data, error) = read_all(slow).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(data.len(), size);
        assert!(started.elapsed() > limit);
    }

    /// A connection with an HTTP/1.1 request sent for a download of
    /// `script`'s output, served over loopback with a turn from `slots`.
    async fn request(script: String, slots: Arc<Semaphore>, stall_limit: Duration) -> tokio::net::TcpStream {
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || {
                let (script, slots) = (script.clone(), slots.clone());
                async move { Body::from_stream(stream(sh(&script), turn(&slots).await, 0, stall_limit).unwrap()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
        conn.write_all(b"GET / HTTP/1.1\r\nHost: keel\r\nConnection: close\r\n\r\n").await.unwrap();
        conn
    }

    /// The response to an HTTP/1.1 request for a download of `script`'s
    /// output, as sent.
    async fn sent(script: &str) -> String {
        let mut conn = request(script.to_owned(), Arc::new(Semaphore::new(1)), STALL_LIMIT).await;
        let mut response = Vec::new();
        let _ = conn.read_to_end(&mut response).await; // may end in a reset
        String::from_utf8_lossy(&response).into_owned()
    }

    #[tokio::test]
    async fn broken_off_downloads_lack_the_last_chunk() {
        let whole = sent("printf whole").await;
        assert!(whole.ends_with("\r\n5\r\nwhole\r\n0\r\n\r\n"), "{whole}");
        let failed = sent("printf partial; exit 3").await;
        assert!(failed.starts_with("HTTP/1.1 200") || failed.is_empty(), "{failed}");
        assert!(!failed.ends_with("0\r\n\r\n"), "a failed archive ended like a whole one:\n{failed}");
    }

    /// The slowest steady download the README promises not to cut off, in
    /// bytes a second.
    const SLOWEST_DOWNLOAD: u64 = 4 << 10;

    #[tokio::test]
    async fn steady_downloads_keep_their_turn() {
        // hyper takes more of the stream only once the socket has room for
        // it, and the kernel reports room only once a third of its send
        // buffer drained: about a megabyte on loopback, the link to a
        // same-host proxy. Until the client took that much, its download
        // looks idle. Read at the slowest promised rate, sped up as much as
        // the limit is shortened here, it must still arrive whole.
        let limit = Duration::from_secs(1);
        let rate = (SLOWEST_DOWNLOAD * STALL_LIMIT.as_secs() / limit.as_secs()) as f64;
        let slots = Arc::new(Semaphore::new(1));
        let mut conn = request(format!("head -c {} /dev/zero", 6 << 20), slots.clone(), limit).await;
        let mut response = Vec::new();
        let mut buf = vec![0; 16 << 10];
        let started = Instant::now();
        let read = async {
            loop {
                // At that rate while git runs: once it's done, the download
                // can't be stopped any more.
                let paced = slots.available_permits() == 0;
                let due = (rate * started.elapsed().as_secs_f64()) as usize;
                if paced && response.len() >= due {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    continue;
                }
                let room = if paced { (due - response.len()).min(buf.len()) } else { buf.len() };
                match conn.read(&mut buf[..room]).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => response.extend_from_slice(&buf[..n]),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(60), read).await.expect("the download hung");
        assert!(response.ends_with(b"\r\n0\r\n\r\n"), "a steady download was cut off after {} bytes", response.len());
    }
}
