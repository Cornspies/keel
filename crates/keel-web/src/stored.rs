//! Sends files as they're stored: those of releases, and Git LFS's. Whole,
//! or the part that's asked for (RFC 9110, section 14), so that a large
//! download that broke off goes on where it did.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

pub(crate) struct Stored<'a> {
    pub path: std::path::PathBuf,
    pub size: u64,
    /// What the content never changes without.
    pub etag: String,
    /// Whether not everybody may have it.
    pub private: bool,
    pub content_type: &'a str,
}

/// What of a file to send.
#[derive(Debug, PartialEq, Eq)]
enum Part {
    Whole,
    /// These bytes: the first, and how many.
    Bytes(u64, u64),
    /// It has nothing of what's asked for.
    Nothing,
}

/// The part of a file of `size` bytes that `range` asks for. Several at
/// once aren't sent in parts, as servers needn't.
fn part(range: &str, size: u64) -> Part {
    let Some((first, last)) = range.trim().strip_prefix("bytes=").and_then(|r| r.split_once('-')) else { return Part::Whole };
    let number = |s: &str| (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().unwrap_or(u64::MAX));
    match (number(first.trim()), number(last.trim())) {
        (None, None) => Part::Whole,
        (None, _) if !first.trim().is_empty() => Part::Whole,
        (_, None) if !last.trim().is_empty() => Part::Whole,
        (Some(first), Some(last)) if last < first => Part::Whole,
        (Some(first), _) if first >= size => Part::Nothing,
        (Some(first), last) => Part::Bytes(first, last.unwrap_or(u64::MAX).min(size - 1) - first + 1),
        // The last so many bytes.
        (None, Some(n)) if n == 0 || size == 0 => Part::Nothing,
        (None, Some(n)) => Part::Bytes(size - n.min(size), n.min(size)),
    }
}

/// Answers a request with `headers` for `file`.
pub(crate) async fn send(file: Stored<'_>, headers: &HeaderMap) -> std::io::Result<Response> {
    let etag = HeaderValue::from_str(&file.etag).map_err(std::io::Error::other)?;
    let is_it = |name| headers.get(name).is_some_and(|v| v == etag);
    let mut res = if is_it(header::IF_NONE_MATCH) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        // A part of what it was when the download began, if that's known.
        let same = !headers.contains_key(header::IF_RANGE) || is_it(header::IF_RANGE);
        let range = headers.get(header::RANGE).filter(|_| same).and_then(|v| v.to_str().ok());
        let mut content = tokio::fs::File::open(&file.path).await?;
        let (first, length, some) = match range.map_or(Part::Whole, |r| part(r, file.size)) {
            Part::Whole => (0, file.size, false),
            Part::Bytes(first, length) => (first, length, true),
            Part::Nothing => {
                let range = [(header::CONTENT_RANGE, format!("bytes */{}", file.size))];
                return Ok((StatusCode::RANGE_NOT_SATISFIABLE, range, "There’s nothing at that place\n").into_response());
            }
        };
        content.seek(std::io::SeekFrom::Start(first)).await?;
        let body = Body::from_stream(ReaderStream::with_capacity(content.take(length), crate::repo::STREAM_CHUNK));
        let mut res = body.into_response();
        if some {
            *res.status_mut() = StatusCode::PARTIAL_CONTENT;
            let range = format!("bytes {first}-{}/{}", first + length - 1, file.size);
            res.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&range).expect("ASCII"));
        }
        res.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        res
    };
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(file.content_type) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::ETAG, etag);
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    // Otherwise caches in front of keel decide themselves, some of them by
    // the file's name, and give it to anybody who asks.
    let cache = if file.private { "private, no-cache" } else { "public, no-cache" };
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    // Whatever someone uploaded, served from keel's origin: never run, or
    // taken for another type than it's sent as.
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(res)
}

/// Whether a request's answer is the start of a download, rather than a
/// look at what's there or a part that follows.
pub(crate) fn begins(method: &axum::http::Method, headers: &HeaderMap) -> bool {
    method == axum::http::Method::GET && !headers.contains_key(header::RANGE) && !headers.contains_key(header::IF_NONE_MATCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts() {
        for (range, expected) in [
            ("bytes=0-", Part::Bytes(0, 10)),
            ("bytes=3-", Part::Bytes(3, 7)),
            ("bytes=0-0", Part::Bytes(0, 1)),
            ("bytes=2-4", Part::Bytes(2, 3)),
            ("bytes=2-99999999999999999999999", Part::Bytes(2, 8)),
            ("bytes=-3", Part::Bytes(7, 3)),
            ("bytes=-30", Part::Bytes(0, 10)),
            ("bytes=10-", Part::Nothing),
            ("bytes=99999999999999999999999-", Part::Nothing),
            ("bytes=-0", Part::Nothing),
            // Not a range, or several: the whole file.
            ("bytes=4-2", Part::Whole),
            ("bytes=-", Part::Whole),
            ("bytes=a-", Part::Whole),
            ("bytes=1-b", Part::Whole),
            ("bytes=+1-2", Part::Whole),
            ("bytes=0-1,3-4", Part::Whole),
            ("lines=0-1", Part::Whole),
            ("", Part::Whole),
        ] {
            assert_eq!(part(range, 10), expected, "{range}");
        }
        assert_eq!((part("bytes=0-", 0), part("bytes=-1", 0)), (Part::Nothing, Part::Nothing));
    }

    #[tokio::test]
    async fn sending() {
        let path = std::env::temp_dir().join(format!("keel-stored-{}", std::process::id()));
        std::fs::write(&path, "0123456789").unwrap();
        let answer = async |asked: &[(header::HeaderName, &str)]| {
            let headers = asked.iter().map(|(k, v)| (k.clone(), HeaderValue::from_str(v).unwrap())).collect();
            let etag = "\"it\"".to_owned();
            let file = Stored { path: path.clone(), size: 10, etag, private: true, content_type: "application/octet-stream" };
            let res = send(file, &headers).await.unwrap();
            let header = |name| res.headers().get(name).map(|v: &HeaderValue| v.to_str().unwrap().to_owned());
            assert_eq!(header(header::CACHE_CONTROL).as_deref().unwrap_or("private, no-cache"), "private, no-cache");
            let (status, range) = (res.status().as_u16(), header(header::CONTENT_RANGE));
            let body = axum::body::to_bytes(res.into_body(), 100).await.unwrap();
            (status, range, String::from_utf8(body.to_vec()).unwrap())
        };
        let part = |range: &str, text: &str| (206, Some(range.to_owned()), text.to_owned());
        let whole = (200, None, "0123456789".to_owned());
        assert_eq!(answer(&[]).await, whole);
        assert_eq!(answer(&[(header::RANGE, "bytes=7-")]).await, part("bytes 7-9/10", "789"));
        assert_eq!(answer(&[(header::RANGE, "bytes=2-3")]).await, part("bytes 2-3/10", "23"));
        assert_eq!(answer(&[(header::RANGE, "bytes=0-")]).await, part("bytes 0-9/10", "0123456789"));
        let nothing = answer(&[(header::RANGE, "bytes=10-")]).await;
        assert_eq!((nothing.0, nothing.1.as_deref()), (416, Some("bytes */10")));
        // The rest of the same file, not of another one.
        assert_eq!(answer(&[(header::RANGE, "bytes=7-"), (header::IF_RANGE, "\"it\"")]).await, part("bytes 7-9/10", "789"));
        assert_eq!(answer(&[(header::RANGE, "bytes=7-"), (header::IF_RANGE, "\"old\"")]).await, whole);
        assert_eq!(answer(&[(header::IF_NONE_MATCH, "\"it\"")]).await, (304, None, String::new()));
        let _ = std::fs::remove_file(&path);
    }
}
