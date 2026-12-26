//! Fetching from another server into a mirror, with git locked down: only
//! http(s), no redirects, no proxies, no credential helpers or prompts, the
//! host pinned to an address the caller checked, and limits on time and
//! size.

use std::io::{BufRead, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;

use crate::incoming::Incoming;
use crate::lfs::check_and_find_pointers;
use crate::{Error, MAX_REFS, Result};

/// Enough for the names of [`MAX_REFS`] refs.
const MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 256 * 1024;

/// How to reach the remote.
pub struct Remote<'a> {
    pub url: &'a str,
    /// Username and password (or token), sent as HTTP Basic auth.
    pub auth: Option<(&'a str, &'a str)>,
    /// Connect to `host:port` at these addresses rather than resolving it
    /// again (which could give a different, internal address).
    pub pin: Option<(&'a str, u16, &'a [IpAddr])>,
}

fn format_curlopt_resolve(host: &str, port: u16, ips: &[IpAddr]) -> Option<String> {
    if ips.is_empty() {
        return None;
    }
    let addrs: Vec<String> = ips
        .iter()
        .map(|ip| match ip {
            IpAddr::V6(v6) => format!("[{v6}]"),
            IpAddr::V4(v4) => v4.to_string(),
        })
        .collect();
    Some(format!("{host}:{port}:{}", addrs.join(",")))
}

fn git(path: &Path, remote: &Remote<'_>) -> Command {
    let mut config: Vec<(&str, String)> = vec![
        ("http.followRedirects", "false".into()),
        ("credential.helper", String::new()),
        ("core.askPass", String::new()),
        ("protocol.allow", "never".into()),
        ("protocol.https.allow", "always".into()),
        ("protocol.http.allow", "always".into()),
        // Every fetch keeps what it gets as a pack, whose growth `run`
        // can watch (rather than as loose objects).
        ("fetch.unpackLimit", "1".into()),
        // Gives up a minute after the last byte. (git's own servers say
        // every few seconds that they are still there.)
        ("http.lowSpeedLimit", "1".into()),
        ("http.lowSpeedTime", "60".into()),
    ];
    if let Some((host, port, ips)) = remote.pin
        && let Some(resolve) = format_curlopt_resolve(host, port, ips)
    {
        config.push(("http.curloptResolve", resolve));
    }
    if let Some((user, pass)) = remote.auth {
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        config.push(("http.extraHeader", format!("Authorization: Basic {basic}")));
    }
    let mut cmd = crate::git();
    cmd.arg("--git-dir")
        .arg(path)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    crate::standard_env(&mut cmd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "http:https")
        // As environment, not arguments, so credentials don't show in `ps`.
        .env("GIT_CONFIG_COUNT", config.len().to_string());
    for (i, (key, value)) in config.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), key).env(format!("GIT_CONFIG_VALUE_{i}"), value);
    }
    cmd
}

/// What a failed git command says about why, for people to read.
fn failure(stderr: &str) -> Error {
    let msg = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("git failed").trim();
    // It would ask for them if it could.
    if msg.contains("could not read Username") || msg.contains("could not read Password") {
        return Error::Other("the server wants a username and password: it's private, or there's nothing at this address".into());
    }
    Error::Other(msg.trim_start_matches("fatal: ").to_owned())
}

/// Runs `cmd`, killing it after `limit`, or once `watch` returns an error.
/// Returns stdout. What a killed fetch leaves behind goes with its
/// quarantine (see [`Incoming`]).
fn run(mut cmd: Command, limit: Duration, watch: impl FnMut() -> Result<()>) -> Result<String> {
    let out = match crate::run_watched(&mut cmd, Vec::new(), limit, MAX_STDOUT_BYTES, MAX_STDERR_BYTES, watch) {
        Err(Error::TimedOut) => return Err(Error::Other(format!("timed out after {} minutes", limit.as_secs() / 60))),
        out => out?,
    };
    if !out.status.success() {
        return Err(failure(&String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// How far a fetch is, for its caller, who can stop it with an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetching {
    /// So many bytes arrived so far.
    Arrived(u64),
    /// All of it arrived and is fine, and the repository changes now. (Not
    /// said if nothing in it does.)
    MovingIn,
}

/// Makes the bare repository at `path` match the remote's branches and
/// tags (deleting those gone there; other refs are left alone), and points
/// HEAD at the remote's default branch. Stops after `limit`, or once `watch`
/// returns an error: then, as after any other error, its branches and tags
/// are as they were. Returns the Git LFS files that what arrived points to:
/// (oid, size).
pub fn mirror_fetch(
    path: &Path,
    remote: &Remote<'_>,
    limit: Duration,
    watch: impl FnMut(Fetching) -> Result<()>,
) -> Result<Vec<(String, u64)>> {
    fetch_refs(path, remote, limit, watch, MAX_REFS, &["refs/heads/*", "refs/tags/*"], false)
}

/// Like [`mirror_fetch`], for an import: with `pulls`, also fetches the
/// heads of pull requests ([`PULLS`]). Fails if there are such refs in the
/// repository already: they're somebody's work, not the source's.
pub fn import_fetch(
    path: &Path,
    remote: &Remote<'_>,
    limit: Duration,
    pulls: bool,
    watch: impl FnMut(Fetching) -> Result<()>,
) -> Result<Vec<(String, u64)>> {
    let patterns = ["refs/heads/*", "refs/tags/*", PULLS];
    fetch_refs(path, remote, limit, watch, MAX_REFS, if pulls { &patterns } else { &patterns[..2] }, true)
}

/// Where GitHub and Gitea have the heads of pull requests.
const PULLS: &str = "refs/pull/*/head";

/// Fetches the remote's refs that match `patterns` (if there are at most
/// `max_refs`) to the same names, replacing those here and deleting the
/// ones it doesn't have; or if it's the `first` time, fails if there are
/// any here. Returns the Git LFS files that what arrived points to.
///
/// git fetches into a quarantine ([`Incoming`]), and the repository only
/// changes once everything arrived and is fine: then the objects move in,
/// and the refs all at once. A fetch that fails or is stopped before that
/// changes nothing, so callers have either all of its changes to handle or
/// none, and the next fetch brings them again.
fn fetch_refs(
    path: &Path,
    remote: &Remote<'_>,
    limit: Duration,
    mut watch: impl FnMut(Fetching) -> Result<()>,
    max_refs: usize,
    patterns: &[&str],
    first: bool,
) -> Result<Vec<(String, u64)>> {
    let ours = matching_refs(path, patterns)?;
    if first && !ours.is_empty() {
        return Err(Error::Other("something was added here meanwhile, which the import would replace".into()));
    }
    let incoming = Incoming::create(path, INCOMING, &[])?;
    // git takes a name that begins with `/`, and nothing else.
    let trace = std::path::absolute(incoming.0.join("trace"))?;
    let (arriving, refs) = (incoming.0.join("objects"), incoming.0.join("refs"));
    let mut fetch = git(&incoming.0, remote);
    fetch
        .env("GIT_TRACE2_EVENT", &trace)
        .args(["fetch", "--quiet", "--no-write-fetch-head", "--no-auto-gc", "--no-tags", "--"])
        .arg(remote.url)
        .args(patterns.iter().map(|p| format!("+{p}:{p}")));
    let mut count_refs = Instant::now();
    run(fetch, limit, || {
        if one_by_one(&arriving) {
            return Err(only_files());
        }
        watch(Fetching::Arrived(incoming.bytes()))?;
        // Each is a file of its own there. Counting many takes a while.
        let now = Instant::now();
        if now >= count_refs {
            if count_files(&refs, max_refs) > max_refs {
                return Err(too_many_refs(max_refs, patterns));
            }
            count_refs = Instant::now() + 20 * now.elapsed();
        }
        Ok(())
    })?;
    let objects = incoming.objects()?;
    watch(Fetching::Arrived(objects.iter().map(|(_, len)| len).sum()))?;
    if !checked_by_git(&trace, &objects)? {
        return Err(only_files());
    }
    // Or everything that was there before would be checked again.
    incoming.stop_borrowing()?;
    let pointers = check_and_find_pointers(&arriving)?;
    let theirs = matching_refs(&incoming.0, patterns)?;
    if theirs.len() > max_refs {
        return Err(too_many_refs(max_refs, patterns));
    }

    let mut head = git(path, remote);
    head.args(["ls-remote", "--symref", "--"]).arg(remote.url).arg("HEAD");
    let out = run(head, Duration::from_secs(60), || Ok(()))?;
    let branch = out
        .lines()
        .find_map(|l| l.strip_prefix("ref: ")?.strip_suffix("\tHEAD"))
        .map(str::to_owned);

    if !objects.is_empty() || ours != theirs {
        watch(Fetching::MovingIn)?;
    }
    incoming.move_objects(path, &objects)?;
    update_refs(path, &ours, &theirs)?;
    // Nothing may fail the fetch once refs moved (they'd go unhandled):
    // the next one tries again.
    if let Some(branch) = branch
        && branch.starts_with("refs/heads/")
        && let Ok(repo) = crate::read::open_bare(path)
        && repo.find_reference(&branch).is_ok()
    {
        let _ = repo.set_head(&branch);
    }
    Ok(pointers)
}

/// The quarantine a fetch uses (see [`Incoming`]).
pub(crate) const INCOMING: &str = "incoming.git";

/// Why keel doesn't fetch from a web server that isn't a git server but has
/// a repository's files ("dumb HTTP", in git's words): git doesn't check
/// what it gets from there (`fetch.fsckObjects`), only what a git server
/// sends.
fn only_files() -> Error {
    Error::Other("that server only has the repository's files, and keel only fetches from git servers".into())
}

/// Whether what git has written to `objects` so far tells that it gets the
/// repository's files one by one. A git server sends a pack, which is
/// written as `pack/tmp_pack_…`.
fn one_by_one(objects: &Path) -> bool {
    let names = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().into_encoded_bytes());
    names(objects).any(|name| name.len() == 2 || name.starts_with(b"tmp_pack_"))
        || names(&objects.join("pack")).any(|name| name.ends_with(b".temp"))
}

/// Whether git checked all of `objects`, which it fetched, by the `trace`
/// it left: a list of what it did, one JSON object per line, which the
/// server has no part in.
fn checked_by_git(trace: &Path, objects: &[(PathBuf, u64)]) -> Result<bool> {
    let packs = objects.iter().filter(|(path, _)| path.extension().is_some_and(|e| e == "pack")).count();
    if objects.iter().any(|(path, _)| !path.starts_with("pack")) {
        return Ok(false);
    }
    if packs == 0 {
        return Ok(true);
    }
    let mut checked = 0;
    for line in std::io::BufReader::new(std::fs::File::open(trace)?).split(b'\n') {
        let line = line?;
        let has = |part: &str| line.windows(part.len()).any(|w| w == part.as_bytes());
        // Text in there has `\"` for every quote, so an address, say, can't
        // pass for these.
        if line.starts_with(br#"{"event":"child_start""#) && has(r#""argv":["git","index-pack","#) && has(r#","--strict"#) {
            checked += 1;
        }
    }
    Ok(packs <= checked)
}

fn too_many_refs(max: usize, patterns: &[&str]) -> Error {
    Error::Other(if patterns.contains(&PULLS) {
        format!("it has more than {max} branches, tags and pull requests, the most that keel takes. It may work without issues and pull requests")
    } else {
        format!("it has more than {max} branches and tags, the most that keel takes")
    })
}

/// How many files are in the folder `dir` and those in it, or if that's
/// more than `enough`, at least one more.
fn count_files(dir: &Path, enough: usize) -> usize {
    let mut count = 0;
    let mut folders = vec![dir.to_owned()];
    while let Some(dir) = folders.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(entry.path());
            } else {
                count += 1;
            }
            if count > enough {
                return count;
            }
        }
    }
    count
}

/// Removes what a fetch into the repository at `repo` that was cut off
/// (keel stopped, say) left, if anything: for when no fetch into it may
/// come any more (it's no longer a mirror), or none is running (keel is
/// starting).
pub fn remove_leftover_fetch(repo: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(repo.join(INCOMING)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Refs by their names as git has them, which needn't be UTF-8, and what
/// they point at.
pub(crate) type RawRefs = std::collections::BTreeMap<Vec<u8>, git2::Oid>;

/// The refs of the repository at `path` that match `patterns`, and what
/// they point at.
pub(crate) fn matching_refs(path: &Path, patterns: &[&str]) -> Result<RawRefs> {
    let repo = crate::read::open_bare(path)?;
    let _room = crate::refs::room_for_refs(path);
    let mut refs = RawRefs::new();
    for pattern in patterns {
        for r in repo.references_glob(pattern)? {
            let r = r?;
            if let Some(target) = r.target() {
                refs.insert(r.name_bytes().to_owned(), target);
            }
        }
    }
    Ok(refs)
}

/// `refs/heads/a/b`'s folders: `refs`, `refs/heads` and `refs/heads/a`.
fn folders(name: &[u8]) -> impl Iterator<Item = &[u8]> {
    (0..name.len()).filter(|&i| name[i] == b'/').map(move |i| &name[..i])
}

/// Moves the refs of the repository at `path` from `ours` to `theirs`,
/// deleting those only in `ours`, in one transaction: one ref that isn't
/// where `ours` says any more, and none move. Only deletions that make way
/// for new refs go first, in a transaction of their own.
fn update_refs(path: &Path, ours: &RawRefs, theirs: &RawRefs) -> Result<()> {
    // git can't delete `a` and create `a/b` (or the other way around) in
    // one transaction; `git fetch --prune` deletes first too.
    let created: std::collections::HashSet<&[u8]> =
        theirs.keys().filter(|name| !ours.contains_key(*name)).map(Vec::as_slice).collect();
    let created_folders: std::collections::HashSet<&[u8]> = created.iter().flat_map(|name| folders(name)).collect();
    let in_the_way = |name: &[u8]| created_folders.contains(name) || folders(name).any(|f| created.contains(f));
    // A command for `update-ref -z`, which takes the name as it is and
    // ends each field with NUL.
    let command = |verb: &str, name: &[u8], ids: &[git2::Oid]| {
        let mut line = format!("{verb} ").into_bytes();
        line.extend_from_slice(name);
        for id in ids {
            line.push(0);
            line.extend_from_slice(id.to_string().as_bytes());
        }
        line.push(0);
        line
    };
    let (mut first, mut rest) = (Vec::new(), Vec::new());
    for (name, old) in ours {
        match theirs.get(name) {
            None if in_the_way(name) => first.push(command("delete", name, &[*old])),
            None => rest.push(command("delete", name, &[*old])),
            Some(new) if new != old => rest.push(command("update", name, &[*new, *old])),
            Some(_) => {}
        }
    }
    for (name, new) in theirs.iter().filter(|(name, _)| !ours.contains_key(*name)) {
        rest.push(command("create", name, &[*new]));
    }
    for batch in [first, rest] {
        if batch.is_empty() {
            continue;
        }
        let mut child = crate::command()
            .arg("--git-dir")
            .arg(path)
            .args(["update-ref", "--stdin", "-z"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        // git commits the transaction at the end of its input.
        let written = child.stdin.take().expect("piped").write_all(&batch.concat());
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(failure(&String::from_utf8_lossy(&out.stderr)));
        }
        written?;
    }
    Ok(())
}

/// The remote's branches and tags.
pub fn ls_remote(path: &Path, remote: &Remote<'_>) -> Result<crate::Refs> {
    let mut cmd = git(path, remote);
    cmd.args(["ls-remote", "--heads", "--tags", "--"]).arg(remote.url);
    let out = run(cmd, Duration::from_secs(120), || Ok(()))?;
    let mut refs = crate::Refs::new();
    for line in out.lines() {
        let Some((id, name)) = line.split_once('\t') else { continue };
        // `^{}` lines are what annotated tags point at.
        if name.ends_with("^{}") {
            continue;
        }
        if let Ok(id) = git2::Oid::from_str(id) {
            refs.insert(name.to_owned(), id);
        }
    }
    Ok(refs)
}

/// Makes the remote's branches and tags match the bare repository at
/// `path`, deleting there what's gone here (other refs are left alone).
pub fn mirror_push(path: &Path, remote: &Remote<'_>, limit: Duration) -> Result<()> {
    let mut cmd = git(path, remote);
    cmd.args(["push", "--prune", "--quiet", "--no-verify", "--"])
        .arg(remote.url)
        .args(["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]);
    run(cmd, limit, || Ok(())).map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn refuses_other_protocols() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        // A local path would read any repository on the server.
        let source = dir.path().join("src.git");
        crate::create_bare(&source, "main").unwrap();
        for url in [source.to_str().unwrap().to_owned(), format!("file://{}", source.display()), "ext::sh -c id".into()] {
            let remote = Remote { url: &url, auth: None, pin: None };
            assert!(mirror_fetch(&path, &remote, Duration::from_secs(10), |_| Ok(())).is_err(), "{url}");
            assert!(!path.join("incoming.git").exists(), "{url}");
        }
    }

    /// For what may be `max` bytes.
    fn at_most(max: u64) -> impl FnMut(Fetching) -> Result<()> {
        move |fetching| match fetching {
            Fetching::Arrived(bytes) if bytes > max => Err(Error::Other(format!("it's larger than {max} bytes"))),
            _ => Ok(()),
        }
    }

    /// Serves the repositories in `root` with `git http-backend` (git's
    /// smart HTTP), one request per connection. Returns the URL.
    fn serve(root: &Path) -> String {
        serve_stalling(root, usize::MAX)
    }

    /// Like [`serve`], but stops sending (keeping the connection open)
    /// after `after` bytes of a response's body, as a slow server does.
    fn serve_stalling(root: &Path, after: usize) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let root = root.to_owned();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let root = root.clone();
                std::thread::spawn(move || respond(&root, stream, after));
            }
        });
        url
    }

    fn respond(root: &Path, mut stream: std::net::TcpStream, after: usize) {
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let mut words = request.split_whitespace();
        let (method, target) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut headers = std::collections::HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let Some((name, value)) = line.trim_end().split_once(':') else { break };
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let header = |name: &str| headers.get(name).cloned().unwrap_or_default();
        if header("expect").eq_ignore_ascii_case("100-continue") {
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
        }
        let mut body = vec![0; header("content-length").parse().unwrap_or(0)];
        reader.read_exact(&mut body).unwrap();
        let mut cgi = Command::new("git")
            .arg("http-backend")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", method)
            .env("PATH_INFO", path)
            .env("QUERY_STRING", query)
            .env("CONTENT_TYPE", header("content-type"))
            .env("CONTENT_LENGTH", body.len().to_string())
            .env("HTTP_CONTENT_ENCODING", header("content-encoding"))
            .env("GIT_PROTOCOL", header("git-protocol"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        cgi.stdin.take().unwrap().write_all(&body).unwrap();
        let out = cgi.wait_with_output().unwrap().stdout;
        // CGI headers (with the status, if not 200), then the body.
        let end = out.windows(4).position(|w| w == b"\r\n\r\n").expect("CGI headers");
        let cgi_headers = String::from_utf8_lossy(&out[..end]);
        let status = cgi_headers.lines().find_map(|l| l.strip_prefix("Status: ")).unwrap_or("200 OK");
        let rest: String =
            cgi_headers.lines().filter(|l| !l.starts_with("Status: ")).map(|l| format!("{l}\r\n")).collect();
        stream.write_all(format!("HTTP/1.1 {status}\r\n{rest}Connection: close\r\n\r\n").as_bytes()).unwrap();
        let body = &out[end + 4..];
        if body.len() <= after {
            stream.write_all(body).unwrap();
        } else {
            // git may be stopped meanwhile.
            let _ = stream.write_all(&body[..after]);
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    /// Serves the files in `root` as any web server does, one request per
    /// connection; those whose names contain `endless` go on for as long as
    /// somebody reads. Returns the URL.
    fn serve_files(root: &Path, endless: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let root = root.to_owned();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let root = root.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    let mut line = String::new();
                    while line != "\r\n" {
                        line.clear();
                        reader.read_line(&mut line).unwrap();
                    }
                    let path = request.split_whitespace().nth(1).unwrap().split('?').next().unwrap();
                    if !endless.is_empty() && path.contains(endless) {
                        stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
                        while stream.write_all(&[7; 64 << 10]).is_ok() {}
                        return;
                    }
                    let (status, body) = match std::fs::read(root.join(path.trim_start_matches('/'))) {
                        Ok(body) => ("200 OK", body),
                        Err(_) => ("404 Not Found", Vec::new()),
                    };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&body));
                });
            }
        });
        url
    }

    /// git checks nothing that it gets from there.
    #[test]
    fn only_from_git_servers() {
        let root = tempfile::tempdir().unwrap();
        let (s, up) = upstream(root.path());
        s.write("a.txt", "a");
        let first = s.commit("first");
        s.git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        let path = root.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        // Something is there already, as at a mirror's later syncs.
        let real = format!("{}/up.git", serve(root.path()));
        let fetch = |url: &str| mirror_fetch(&path, &Remote { url, auth: None, pin: None }, Duration::from_secs(60), at_most(1 << 30));
        assert!(fetch(&real).unwrap().is_empty());
        let pointer = |c: &str| format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n", c.repeat(64));
        s.write("large.bin", &pointer("b"));
        s.commit("second");
        s.write("large.bin", &pointer("c"));
        let third = s.commit("third");
        s.git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        let tip = || crate::GitRepo::open(&path).unwrap().branch_tip("main").unwrap();
        for (packed, endless) in [(false, ""), (true, ""), (false, "up.git/objects/"), (true, "pack-")] {
            if packed {
                s.git(&["--git-dir", up.to_str().unwrap(), "repack", "-q", "-a", "-d"]);
            }
            s.git(&["--git-dir", up.to_str().unwrap(), "update-server-info"]);
            let started = Instant::now();
            let e = fetch(&format!("{}/up.git", serve_files(root.path(), endless))).unwrap_err().to_string();
            assert_eq!(e, "that server only has the repository's files, and keel only fetches from git servers", "{packed} {endless}");
            assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
            assert!(tip() == first && !path.join("incoming.git").exists());
        }
        // Every version of the large file.
        assert_eq!(fetch(&real).unwrap(), ["b", "c"].map(|c| (c.repeat(64), 1)));
        assert_eq!(tip(), third);
        assert!(fetch(&real).unwrap().is_empty(), "nothing new");
    }

    /// Imports only fill empty repositories, and mirrors change nothing
    /// that their caller doesn't let them, whether commits came or not.
    #[test]
    fn what_is_here_stays() {
        let root = tempfile::tempdir().unwrap();
        let (s, up) = upstream(root.path());
        s.write("a.txt", "a");
        let first = s.commit("first");
        s.write("a.txt", "b");
        let second = s.commit("second");
        s.git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        let url = format!("{}/up.git", serve(root.path()));
        let remote = Remote { url: &url, auth: None, pin: None };
        let path = root.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        let tip = || crate::GitRepo::open(&path).unwrap().branch_tip("main");
        let import = || import_fetch(&path, &remote, Duration::from_secs(60), true, |_| Ok(()));
        s.git(&["push", "-q", path.to_str().unwrap(), &format!("{first}:refs/heads/main")]);
        let e = import().unwrap_err().to_string();
        assert!(e.starts_with("something was added here"), "{e}");
        assert_eq!(tip(), Some(first));
        s.git(&["--git-dir", path.to_str().unwrap(), "update-ref", "-d", "refs/heads/main"]);
        import().unwrap();
        assert_eq!(tip(), Some(second));

        // Everything that the other one has now is here already.
        s.git(&["push", "-q", "--force", up.to_str().unwrap(), &format!("{first}:refs/heads/main")]);
        let mirror = |mut may: Option<Error>| {
            mirror_fetch(&path, &remote, Duration::from_secs(60), move |fetching| match fetching {
                Fetching::MovingIn => may.take().map_or(Ok(()), Err),
                Fetching::Arrived(_) => Ok(()),
            })
        };
        let e = mirror(Some(Error::Other("not now".into()))).unwrap_err().to_string();
        assert_eq!((e.as_str(), tip()), ("not now", Some(second)));
        mirror(None).unwrap();
        assert_eq!(tip(), Some(first));
        // Nothing to change, nothing to ask.
        mirror(Some(Error::Other("not now".into()))).unwrap();
    }

    #[test]
    fn too_many_branches() {
        let root = tempfile::tempdir().unwrap();
        let (s, up) = upstream(root.path());
        s.write("a.txt", "a");
        let tip = s.commit("first");
        s.git(&["push", "-q", up.to_str().unwrap(), "main"]);
        let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        (0..99).for_each(|i| packed.push_str(&format!("{tip} refs/heads/b{i:02}\n")));
        std::fs::write(up.join("packed-refs"), packed).unwrap();
        let path = root.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        let url = format!("{}/up.git", serve(root.path()));
        let fetch = |max| {
            let remote = Remote { url: &url, auth: None, pin: None };
            fetch_refs(&path, &remote, Duration::from_secs(60), |_| Ok(()), max, &["refs/heads/*", "refs/tags/*"], false)
        };
        let e = fetch(99).unwrap_err().to_string();
        assert_eq!(e, "it has more than 99 branches and tags, the most that keel takes");
        assert!(matching_refs(&path, &["refs/*"]).unwrap().is_empty());
        fetch(100).unwrap();
        assert_eq!(matching_refs(&path, &["refs/*"]).unwrap().len(), 100);
        assert_eq!((count_files(&up, 5), count_files(&up.join("refs"), 5)), (6, 1));
    }

    /// `len` letters that don't compress much.
    fn noise(len: usize) -> String {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                char::from(b'a' + (x % 26) as u8)
            })
            .collect()
    }

    /// An empty repository `up.git` in `root` to fetch from, and a scratch
    /// repository to push to it from.
    fn upstream(root: &Path) -> (crate::read::tests::Scratch, PathBuf) {
        let s = crate::read::tests::Scratch::new();
        let up = root.join("up.git");
        s.git(&["init", "-q", "--bare", "-b", "main", up.to_str().unwrap()]);
        (s, up)
    }

    /// The sizes of a repository's packs, and of all their files.
    fn pack_sizes(repo: &Path) -> (u64, u64) {
        let mut sizes = (0, 0);
        for file in std::fs::read_dir(repo.join("objects/pack")).unwrap().flatten() {
            let len = file.metadata().unwrap().len();
            if file.path().extension().is_some_and(|e| e == "pack") {
                sizes.0 += len;
            }
            sizes.1 += len;
        }
        sizes
    }

    #[test]
    fn nothing_changes_past_the_limit() {
        let root = tempfile::tempdir().unwrap();
        let (s, up) = upstream(root.path());
        // Many small files: the pack's index is about as large again.
        for i in 0..400 {
            s.write(&format!("f{i}.txt"), &format!("file {i}\n"));
        }
        let tip = s.commit("files");
        s.git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        let url = format!("{}/up.git", serve(root.path()));
        let remote = Remote { url: &url, auth: None, pin: None };
        let limit = Duration::from_secs(60);
        let probe = root.path().join("probe.git");
        crate::create_bare(&probe, "main").unwrap();
        mirror_fetch(&probe, &remote, limit, |_| Ok(())).unwrap();
        let (pack, all) = pack_sizes(&probe);
        assert!(pack < all - 1, "{pack} {all}");

        // Room for the pack (so it's not stopped while it arrives), not for
        // its indexes: refused, keeping nothing, so the next try is too.
        let path = root.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        for _ in 0..2 {
            let e = mirror_fetch(&path, &remote, limit, at_most(all - 1)).unwrap_err();
            assert!(e.to_string().contains("larger than"), "{e}");
            assert!(matching_refs(&path, &["refs/*"]).unwrap().is_empty(), "no refs moved");
            assert_eq!(pack_sizes(&path), (0, 0), "no objects kept");
            assert!(!path.join("incoming.git").exists());
        }
        // (git also has a note in there while it works, `pack-….keep`.)
        mirror_fetch(&path, &remote, limit, at_most(all + 200)).unwrap();
        assert_eq!(crate::GitRepo::open(&path).unwrap().branch_tip("main"), Some(tip));
        assert_eq!(pack_sizes(&path), (pack, all));
        assert!(!path.join("incoming.git").exists());
    }

    #[test]
    fn stops_a_fetch_past_the_limit_while_it_arrives() {
        let root = tempfile::tempdir().unwrap();
        let (s, up) = upstream(root.path());
        s.write("noise.txt", &noise(4 << 20));
        s.commit("noise");
        s.git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        // The server stalls after 2 MiB of the pack: only the watch on the
        // quarantine (not the check once git is done) can stop it in time.
        let url = format!("{}/up.git", serve_stalling(root.path(), 2 << 20));
        let remote = Remote { url: &url, auth: None, pin: None };
        let path = root.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        let e = mirror_fetch(&path, &remote, Duration::from_secs(30), at_most(1 << 20)).unwrap_err();
        assert!(e.to_string().contains("larger than"), "{e}");
        assert!(matching_refs(&path, &["refs/*"]).unwrap().is_empty());
        assert_eq!(pack_sizes(&path), (0, 0));
        assert!(!path.join("incoming.git").exists());
    }

    #[test]
    fn counts_only_whats_new() {
        let root = tempfile::tempdir().unwrap();
        let (s, up) = upstream(root.path());
        s.write("noise.txt", &noise(1 << 20));
        s.commit("noise");
        let push = || s.git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        push();
        let url = format!("{}/up.git", serve(root.path()));
        let remote = Remote { url: &url, auth: None, pin: None };
        let limit = Duration::from_secs(60);
        let path = root.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        mirror_fetch(&path, &remote, limit, |_| Ok(())).unwrap();
        assert!(pack_sizes(&path).0 > 256 << 10);

        // The quarantine borrows the repository's objects, so git asks only
        // for what's new, and only that counts.
        s.write("a.txt", "a");
        let tip = s.commit("small");
        push();
        mirror_fetch(&path, &remote, limit, at_most(64 << 10)).unwrap();
        assert_eq!(crate::GitRepo::open(&path).unwrap().branch_tip("main"), Some(tip));
    }

    #[test]
    fn follows_the_remote() {
        let root = tempfile::tempdir().unwrap();
        let (s, up) = upstream(root.path());
        s.write("a.txt", "a");
        let first = s.commit("first");
        s.git(&["branch", "gone"]);
        s.git(&["branch", "topic"]);
        s.git(&["branch", "nested/x"]);
        s.git(&["tag", "-a", "v1", "-m", "first"]);
        s.git(&["update-ref", "refs/pull/1/head", &first.to_string()]);
        let push = || s.git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        push();
        // git allows names that aren't UTF-8.
        let cafe = b"refs/heads/caf\xe9";
        let made = Command::new("git")
            .arg("--git-dir")
            .arg(&up)
            .arg("update-ref")
            .arg(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(cafe))
            .arg(first.to_string())
            .status()
            .unwrap();
        assert!(made.success());
        let url = format!("{}/up.git", serve(root.path()));
        let remote = Remote { url: &url, auth: None, pin: None };
        let limit = Duration::from_secs(60);
        let path = root.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        // Left by a fetch that was killed.
        std::fs::create_dir_all(path.join("incoming.git/objects")).unwrap();
        let mirrored = ["refs/heads/*", "refs/tags/*"];
        let refs = |repo: &Path, patterns: &[&str]| matching_refs(repo, patterns).unwrap();
        mirror_fetch(&path, &remote, limit, |_| Ok(())).unwrap();
        assert_eq!(refs(&path, &["refs/*"]), refs(&up, &mirrored));
        assert!(refs(&path, &mirrored).contains_key(&cafe[..]));
        assert!(!path.join("incoming.git").exists());

        // Deleted (`caf\xe9` too), moved and new branches (`topic/next`
        // where `topic` was, and `nested` where `nested/x` was), and a new
        // default branch. Refs it doesn't fetch stay.
        s.write("b.txt", "b");
        let second = s.commit("second");
        s.git(&["branch", "-D", "gone", "topic", "nested/x"]);
        s.git(&["branch", "topic/next"]);
        s.git(&["branch", "nested"]);
        push();
        s.git(&["--git-dir", up.to_str().unwrap(), "symbolic-ref", "HEAD", "refs/heads/topic/next"]);
        let repo = crate::GitRepo::open(&path).unwrap();
        repo.update_ref("refs/pull/7/head", Some(first), None).unwrap();
        mirror_fetch(&path, &remote, limit, |_| Ok(())).unwrap();
        assert_eq!(refs(&path, &mirrored), refs(&up, &mirrored));
        assert!(!refs(&path, &mirrored).contains_key(&cafe[..]), "deleted there too");
        assert_eq!(refs(&path, &mirrored)[&b"refs/heads/topic/next"[..]], second);
        assert_eq!(refs(&path, &["refs/pull/*/head"]).len(), 1, "left alone");
        let mirror = git2::Repository::open_bare(&path).unwrap();
        assert_eq!(mirror.find_reference("HEAD").unwrap().symbolic_target().unwrap(), Some("refs/heads/topic/next"));

        // Imports bring pull requests' heads too, if they're wanted.
        let patterns = ["refs/heads/*", "refs/tags/*", "refs/pull/*/head"];
        for pulls in [false, true] {
            let path = root.path().join(format!("import-{pulls}.git"));
            crate::create_bare(&path, "main").unwrap();
            import_fetch(&path, &remote, limit, pulls, |_| Ok(())).unwrap();
            assert_eq!(refs(&path, &["refs/*"]), refs(&up, if pulls { &patterns } else { &mirrored }));
            assert_eq!(refs(&path, &["refs/pull/*/head"]).get(&b"refs/pull/1/head"[..]), pulls.then_some(&first));
        }
    }

    #[test]
    fn format_curlopt_resolve_formats_multiple_ips() {
        let ips: Vec<IpAddr> = vec!["198.51.100.1".parse().unwrap(), "2001:db8::1".parse().unwrap()];
        assert_eq!(
            format_curlopt_resolve("git.example.com", 443, &ips).as_deref(),
            Some("git.example.com:443:198.51.100.1,[2001:db8::1]")
        );
        assert_eq!(format_curlopt_resolve("git.example.com", 443, &[]), None);
    }
}
