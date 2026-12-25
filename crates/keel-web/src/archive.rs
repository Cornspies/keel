//! Downloading a branch, tag or commit as `.tar.gz` or `.zip`, streamed
//! from `git archive`.

use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Version, header};
use axum::response::IntoResponse;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use keel_git::{ArchiveFormat, Oid, archive_command};

use crate::error::AppResult;
use crate::extract::Path;
use crate::git_output::{Ended, Job, Running};
use crate::repo::{load, with_git};
use crate::session::Viewer;
use crate::turns::{Busy, Limits, Turn, delivered};
use crate::{AppError, AppState};

/// Turns to download an archive, which git makes as it goes. A client that
/// keeps reading may take as long as it needs (a large archive over a slow
/// connection), unless others wait and it's slower than most connections
/// are.
pub(crate) const ARCHIVE_TURNS: Limits = Limits {
    all: 4,
    anonymous: 3,
    per_account: 2,
    // Proxies wait a minute for an answer.
    wait: Duration::from_secs(30),
    slow_rate: 64 * 1024,
    idle: Duration::from_secs(60),
    lead: 1,
    // Clients reading 4 KB/s or more keep going.
    unread: Duration::from_secs(10 * 60),
    longest: Duration::MAX,
};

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
    let turn = state.archive_turns.turn(viewer.map(|v| v.id)).await.map_err(|why| {
        AppError::Busy(match why {
            Busy::Account => "You’re downloading other archives already. Try again once one is done, or clone the repository.".into(),
            Busy::Server => "Many archives are being downloaded at the moment. Try again in a minute, or clone the repository.".into(),
        })
    })?;
    let cmd = archive_command(&state.core.repo_path(&repo), commit, format, &base);
    let mut res = Body::from_stream(stream(cmd, turn, repo.id)?).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(format.content_type()));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{base}.{}\"", format.extension())) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::ETAG, HeaderValue::from_str(&etag).expect("hex"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    Ok(res)
}

/// Runs `cmd` (`git archive`) and streams its output.
///
/// git's output ends alike whether it finished, failed or was stopped, so
/// the stream only ends once git exited successfully, and fails otherwise.
/// hyper then closes the connection without the response's last chunk:
/// clients and caches see the download broke off, instead of taking part
/// of an archive for all of it.
fn stream(cmd: std::process::Command, turn: Turn, repo: i64) -> std::io::Result<impl Stream<Item = std::io::Result<Bytes>> + Send + 'static> {
    let progress = turn.progress();
    let job = Job { turn, progress: progress.clone(), push: false, what: "git archive", repo };
    let (git, _, output) = Running::start(cmd, job)?;
    tokio::spawn(git.finish());
    let whole = futures_util::stream::unfold(Some(output), |output| async move {
        let mut output = output?;
        match output.next().await {
            Some(chunk) => Some((chunk, Some(output))),
            None if output.ended() == Some(Ended::Fine) => None,
            None => Some((Err(std::io::Error::other("git archive didn't finish")), None)),
        }
    });
    Ok(delivered(Box::pin(whole), progress))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turns::Turns;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    /// A shell command in place of `git archive`.
    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    /// One turn, which ends once nothing was read for `unread`.
    fn one(unread: Duration) -> Turns {
        Turns::new(Limits { all: 1, unread, idle: Duration::from_millis(300), ..ARCHIVE_TURNS })
    }

    async fn output_of(script: &str, turns: &Turns) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static + use<> {
        stream(sh(script), turns.turn(None).await.unwrap(), 0).unwrap()
    }

    /// The data a stream yields, and the error it ends with, if any.
    async fn read_all(s: impl Stream<Item = std::io::Result<Bytes>>) -> (Vec<u8>, Option<std::io::Error>) {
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
        let turns = one(ARCHIVE_TURNS.unread);
        let (data, error) = read_all(output_of("printf whole", &turns).await).await;
        assert_eq!(data, b"whole");
        assert!(error.is_none(), "{error:?}");

        // git's output ends the same way when it fails; the stream mustn't.
        let (data, error) = read_all(output_of("printf partial; echo oops >&2; exit 3", &turns).await).await;
        assert_eq!(data, b"partial");
        assert!(error.is_some(), "a failed archive ended like a whole one");
    }

    #[tokio::test]
    async fn stalled_downloads_stop_with_an_error() {
        let turns = one(Duration::from_millis(100));
        let mut s = Box::pin(output_of("exec yes", &turns).await);
        assert!(s.next().await.unwrap().is_ok());
        // The client stops reading: git is stopped, which frees its turn.
        assert!(turns.turn(Some(1)).await.is_ok(), "git wasn't stopped");
        // What git wrote before is still sent, then the download fails.
        let (_, error) = read_all(s).await;
        assert!(error.is_some(), "a stopped archive ended like a whole one");
    }

    #[tokio::test]
    async fn slow_downloads_finish_unless_others_wait() {
        let turns = one(Duration::from_millis(500));
        // 48 reads of at most 64 KiB, 10 ms apart: as long as one could wait
        // in all, but never waiting long.
        let size = 3 << 20;
        let started = Instant::now();
        let slow = |s: std::pin::Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>, pause: u64| {
            s.then(move |chunk| async move {
                tokio::time::sleep(Duration::from_millis(pause)).await;
                chunk
            })
        };
        let script = format!("head -c {size} /dev/zero");
        let (data, error) = read_all(slow(Box::pin(output_of(&script, &turns).await), 10)).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(data.len(), size);
        assert!(started.elapsed() > Duration::from_millis(400));

        // A tenth of the rate that's asked for, and somebody waits.
        let turns = Turns::new(Limits { all: 1, slow_rate: 4 << 20, idle: Duration::from_millis(300), ..ARCHIVE_TURNS });
        let first = tokio::spawn(read_all(slow(Box::pin(output_of(&script, &turns).await), 150)));
        let started = Instant::now();
        let (data, error) = read_all(output_of(&script, &turns).await).await;
        assert!(error.is_none() && data.len() == size && started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        let (data, error) = first.await.unwrap();
        assert!(error.is_some() && data.len() < size, "a slow download didn't give way");
    }

    /// A connection with an HTTP/1.1 request sent for a download of
    /// `script`'s output, served over loopback with one of `turns`.
    async fn request(script: String, turns: Turns) -> tokio::net::TcpStream {
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || {
                let (script, turns) = (script.clone(), turns.clone());
                async move { Body::from_stream(output_of(&script, &turns).await) }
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
        let mut conn = request(script.to_owned(), one(ARCHIVE_TURNS.unread)).await;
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
        let rate = (SLOWEST_DOWNLOAD * ARCHIVE_TURNS.unread.as_secs() / limit.as_secs()) as f64;
        let turns = one(limit);
        let mut conn = request(format!("head -c {} /dev/zero", 6 << 20), turns.clone()).await;
        let mut response = Vec::new();
        let mut buf = vec![0; 16 << 10];
        let started = Instant::now();
        let read = async {
            loop {
                // At that rate while git runs: once it's done, the download
                // can't be stopped any more.
                let paced = turns.running() > 0;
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
