//! Fetching from another server into a mirror, with git locked down: only
//! http(s), no redirects, no proxies, no credential helpers or prompts, the
//! host pinned to an address the caller checked, and limits on time and
//! size.

use std::io::{Read, Write};
use std::net::IpAddr;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;

use crate::{Error, Result};

const MAX_STDOUT_BYTES: usize = 4 * 1024 * 1024;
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
    let mut cmd = Command::new("git");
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
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

/// Bytes of the packs git is receiving into the repository at `path`.
fn incoming_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path.join("objects/pack")) else { return 0 };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("tmp_pack_"))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

fn read_capped_string(mut reader: impl Read, max: usize) -> String {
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
    String::from_utf8_lossy(&out).into_owned()
}

fn kill_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = Command::new("kill").args(["-KILL", &format!("-{pid}")]).status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn kill(&mut self) {
        if let Some(mut child) = self.0.take() {
            kill_group(&mut child);
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

fn too_large(max: u64) -> Error {
    Error::Other(format!("it's larger than the {} MiB of storage left", max >> 20))
}

/// What a failed git command says about why, for people to read.
fn failure(stderr: &str) -> Error {
    let msg = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("git failed").trim();
    Error::Other(msg.trim_start_matches("fatal: ").to_owned())
}

/// Runs `cmd`, killing it after `limit`, or, with `watch` (a repository and
/// a number of bytes), once the packs it's receiving there grow past that
/// size. Returns stdout. What a killed fetch leaves behind goes with its
/// quarantine (see [`Incoming`]).
fn run(mut cmd: Command, limit: Duration, watch: Option<(&Path, u64)>) -> Result<String> {
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + limit;
    // Read output on threads so a chatty git can't block on a full pipe.
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let mut guard = ChildGuard(Some(child));
    let out = std::thread::spawn(move || read_capped_string(stdout, MAX_STDOUT_BYTES));
    let err = std::thread::spawn(move || read_capped_string(stderr, MAX_STDERR_BYTES));
    let status = loop {
        let child = guard.0.as_mut().expect("child still running");
        if let Some(status) = child.try_wait()? {
            guard.0.take();
            break status;
        }
        if Instant::now() > deadline {
            guard.kill();
            let _ = out.join();
            let _ = err.join();
            return Err(Error::Other(format!("timed out after {} minutes", limit.as_secs() / 60)));
        }
        if let Some((path, max)) = watch
            && incoming_bytes(path) > max
        {
            guard.kill();
            let _ = out.join();
            let _ = err.join();
            return Err(too_large(max));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    if !status.success() {
        return Err(failure(&err));
    }
    Ok(out)
}

/// Makes the bare repository at `path` match the remote's branches and
/// tags (deleting those gone there; other refs are left alone), and points
/// HEAD at the remote's default branch. Stops after `limit`, or once it
/// has fetched more than `max_bytes`: then, as after any other error, the
/// repository is as it was.
pub fn mirror_fetch(path: &Path, remote: &Remote<'_>, limit: Duration, max_bytes: Option<u64>) -> Result<()> {
    fetch_refs(path, remote, limit, max_bytes, &["refs/heads/*", "refs/tags/*"])
}

/// Like [`mirror_fetch`], also fetching the heads of pull requests
/// (`refs/pull/<n>/head` on GitHub and Gitea), for importing them.
pub fn import_fetch(path: &Path, remote: &Remote<'_>, limit: Duration, max_bytes: Option<u64>) -> Result<()> {
    fetch_refs(path, remote, limit, max_bytes, &["refs/heads/*", "refs/tags/*", "refs/pull/*/head"])
}

/// Fetches the remote's refs that match `patterns` to the same names,
/// replacing those here and deleting the ones it doesn't have.
///
/// git fetches into a quarantine ([`Incoming`]), and the repository only
/// changes once everything arrived and fits in `max_bytes`, pack indexes
/// included (they're written after the pack, which is all `run` can
/// watch): then the objects move in, and the refs all at once. A fetch
/// that fails or is stopped before that changes nothing, so callers have
/// either all of its changes to handle or none, and the next fetch brings
/// them again.
fn fetch_refs(path: &Path, remote: &Remote<'_>, limit: Duration, max_bytes: Option<u64>, patterns: &[&str]) -> Result<()> {
    let ours = matching_refs(path, patterns)?;
    let incoming = Incoming::create(path)?;
    let mut fetch = git(&incoming.0, remote);
    fetch
        .args(["fetch", "--quiet", "--no-write-fetch-head", "--no-auto-gc", "--"])
        .arg(remote.url)
        .args(patterns.iter().map(|p| format!("+{p}:{p}")));
    run(fetch, limit, max_bytes.map(|max| (incoming.0.as_path(), max)))?;
    let objects = incoming.objects()?;
    if let Some(max) = max_bytes
        && objects.iter().map(|(_, len)| len).sum::<u64>() > max
    {
        return Err(too_large(max));
    }
    let theirs = matching_refs(&incoming.0, patterns)?;

    let mut head = git(path, remote);
    head.args(["ls-remote", "--symref", "--"]).arg(remote.url).arg("HEAD");
    let out = run(head, Duration::from_secs(60), None)?;
    let branch = out
        .lines()
        .find_map(|l| l.strip_prefix("ref: ")?.strip_suffix("\tHEAD"))
        .map(str::to_owned);

    incoming.move_objects(path, &objects)?;
    update_refs(path, &ours, &theirs)?;
    // Nothing may fail the fetch once refs moved (they'd go unhandled):
    // the next one tries again.
    if let Some(branch) = branch
        && branch.starts_with("refs/heads/")
        && let Ok(repo) = git2::Repository::open_bare(path)
        && repo.find_reference(&branch).is_ok()
    {
        let _ = repo.set_head(&branch);
    }
    Ok(())
}

/// Where a fetch puts what it brings until it's checked: a repository of
/// its own at [`INCOMING`] in the one fetched into, with that one's
/// configuration (its fsck checks) and borrowing its objects, so that git
/// only asks the remote for what's new. Removed when dropped, or if the
/// server stopped meanwhile, by the next fetch or
/// [`remove_leftover_fetch`].
struct Incoming(PathBuf);

const INCOMING: &str = "incoming.git";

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

impl Incoming {
    fn create(repo: &Path) -> Result<Self> {
        let dir = repo.join(INCOMING);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        let incoming = Self(dir);
        for sub in ["objects/info", "objects/pack", "refs"] {
            std::fs::create_dir_all(incoming.0.join(sub))?;
        }
        std::fs::copy(repo.join("config"), incoming.0.join("config"))?;
        std::fs::write(incoming.0.join("HEAD"), "ref: refs/heads/main\n")?;
        // Relative to incoming.git/objects (git resolves alternates against
        // the objects directory, not the file's): the repository's objects.
        std::fs::write(incoming.0.join("objects/info/alternates"), "../../objects\n")?;
        Ok(incoming)
    }

    /// The object files git fetched (paths in `objects`) and their sizes,
    /// in the order they move: loose objects first, and pack indexes last,
    /// as git looks for packs by their index.
    fn objects(&self) -> Result<Vec<(PathBuf, u64)>> {
        let mut found = Vec::new();
        for dir in std::fs::read_dir(self.0.join("objects"))? {
            let dir = dir?;
            let name = dir.file_name().to_string_lossy().into_owned();
            let loose = name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit());
            // Not `info`, which has the alternates.
            if !loose && name != "pack" {
                continue;
            }
            for file in std::fs::read_dir(dir.path())? {
                let file = file?;
                if loose || file.file_name().to_string_lossy().starts_with("pack-") {
                    found.push((Path::new(&name).join(file.file_name()), file.metadata()?.len()));
                }
            }
        }
        found.sort_by_key(|(path, _)| (path.starts_with("pack"), path.extension().is_some_and(|e| e == "idx")));
        Ok(found)
    }

    /// Moves `objects` (see [`objects`](Self::objects)) into the
    /// repository at `repo`. Ones moved before an error are kept there,
    /// unused, until repacking drops them.
    fn move_objects(&self, repo: &Path, objects: &[(PathBuf, u64)]) -> Result<()> {
        for (path, _) in objects {
            let to = repo.join("objects").join(path);
            if let Some(dir) = to.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::rename(self.0.join("objects").join(path), to)?;
        }
        Ok(())
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Refs by their names as git has them, which needn't be UTF-8, and what
/// they point at.
type RawRefs = std::collections::BTreeMap<Vec<u8>, git2::Oid>;

/// The refs of the repository at `path` that match `patterns`, and what
/// they point at.
fn matching_refs(path: &Path, patterns: &[&str]) -> Result<RawRefs> {
    let repo = git2::Repository::open_bare(path)?;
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
    let out = run(cmd, Duration::from_secs(120), None)?;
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
    run(cmd, limit, None).map(|_| ())
}

/// The object a Git LFS pointer file refers to: (oid, size).
pub fn parse_lfs_pointer(data: &[u8]) -> Option<(String, u64)> {
    if data.len() > 1024 {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    if !text.starts_with("version https://git-lfs.github.com/spec/v1\n") {
        return None;
    }
    let (mut oid, mut size) = (None, None);
    for line in text.lines() {
        if let Some(o) = line.strip_prefix("oid sha256:") {
            oid = Some(o.trim().to_owned());
        } else if let Some(s) = line.strip_prefix("size ") {
            size = s.trim().parse().ok();
        }
    }
    let oid = oid.filter(|o| o.len() == 64 && o.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))?;
    Some((oid, size?))
}

impl crate::GitRepo {
    /// The Git LFS pointers in files that ref updates `(old, new)` added
    /// or changed (everything at `new` without `old`, or if `old` is
    /// unknown here): (oid, size), without duplicates. Annotated tags count
    /// as the commit they point at; a tag of a file or a folder (git.git
    /// has one) brings none, and neither do submodules.
    pub fn lfs_pointers(&self, changes: &[(Option<git2::Oid>, git2::Oid)]) -> Result<Vec<(String, u64)>> {
        let mut seen_blobs = std::collections::HashSet::new();
        // Branches and tags share most of their trees, so each tree is read
        // once, however many new refs have it (as on a mirror's first sync).
        let mut seen_trees = std::collections::HashSet::new();
        let mut out = std::collections::BTreeMap::new();
        for (old, new) in changes {
            let Ok(new) = self.repo.find_object(*new, None)?.peel_to_commit() else { continue };
            let known_old = old.and_then(|o| self.repo.find_object(o, None).ok()?.peel_to_commit().ok());
            let blobs: Vec<git2::Oid> = match known_old {
                Some(o) => self.changed_files(o.id(), new.id())?.changed.into_iter().map(|f| f.id).collect(),
                None => self.new_blobs(new.tree_id(), &mut seen_trees)?,
            };
            self.read_pointers(blobs, &mut seen_blobs, &mut out)?;
        }
        Ok(out.into_iter().collect())
    }

    /// The Git LFS pointers in every file the repository holds: (oid,
    /// size), without duplicates. A repository just cloned (a fork) holds
    /// exactly what its branches and tags reach, so for it these are the
    /// pointers of all its history, found without walking that history:
    /// listing each commit's trees can cost far more than the clone did.
    pub fn lfs_pointers_in_objects(&self) -> Result<Vec<(String, u64)>> {
        let odb = self.repo.odb()?;
        let mut ids = Vec::new();
        odb.foreach(|id| {
            ids.push(*id);
            true
        })?;
        let mut out = std::collections::BTreeMap::new();
        for id in ids {
            // Larger files than a pointer can be aren't read.
            let (size, kind) = odb.read_header(id)?;
            if kind != git2::ObjectType::Blob || size > 1024 {
                continue;
            }
            if let Some((data, _)) = self.blob_by_id(id)?
                && let Some((oid, size)) = parse_lfs_pointer(&data)
            {
                out.insert(oid, size);
            }
        }
        Ok(out.into_iter().collect())
    }

    /// The Git LFS pointers in the files of every commit a branch or tag
    /// reaches (all the history a fork gets): (oid, size), without
    /// duplicates. Commits share most of their trees and files, so each is
    /// read once, however many commits have it.
    pub fn lfs_pointers_in_history(&self) -> Result<Vec<(String, u64)>> {
        let mut walk = self.repo.revwalk()?;
        // Refs to something other than a commit (a tag of a file) add none.
        walk.push_glob("refs/heads/*")?;
        walk.push_glob("refs/tags/*")?;
        let mut seen_blobs = std::collections::HashSet::new();
        let mut seen_trees = std::collections::HashSet::new();
        let mut out = std::collections::BTreeMap::new();
        for id in walk {
            let blobs = self.new_blobs(self.repo.find_commit(id?)?.tree_id(), &mut seen_trees)?;
            self.read_pointers(blobs, &mut seen_blobs, &mut out)?;
        }
        Ok(out.into_iter().collect())
    }

    /// Adds the Git LFS pointers among `blobs` not in `seen` (adding them
    /// to it) to `out`. Larger files than a pointer can be aren't read.
    fn read_pointers(
        &self,
        blobs: Vec<git2::Oid>,
        seen: &mut std::collections::HashSet<git2::Oid>,
        out: &mut std::collections::BTreeMap<String, u64>,
    ) -> Result<()> {
        let odb = self.repo.odb()?;
        for id in blobs {
            if !seen.insert(id) {
                continue;
            }
            // `changed_files` lists added submodules too, by their
            // commit, which usually isn't here.
            match odb.read_header(id) {
                Ok((size, git2::ObjectType::Blob)) if size <= 1024 => {}
                Ok(_) => continue,
                Err(e) if e.code() == git2::ErrorCode::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
            if let Some((data, _)) = self.blob_by_id(id)?
                && let Some((oid, size)) = parse_lfs_pointer(&data)
            {
                out.insert(oid, size);
            }
        }
        Ok(())
    }

    /// The files in `tree` and its subtrees, skipping trees already in
    /// `seen` (and adding the ones it reads).
    fn new_blobs(&self, tree: git2::Oid, seen: &mut std::collections::HashSet<git2::Oid>) -> Result<Vec<git2::Oid>> {
        let (mut blobs, mut stack) = (Vec::new(), vec![tree]);
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            for entry in self.repo.find_tree(id)?.iter() {
                match entry.kind() {
                    Some(git2::ObjectType::Tree) => stack.push(entry.id()),
                    Some(git2::ObjectType::Blob) => blobs.push(entry.id()),
                    _ => {} // submodules
                }
            }
        }
        Ok(blobs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incoming_packs() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(incoming_bytes(dir.path()), 0, "no objects directory yet");
        let pack = dir.path().join("objects/pack");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(pack.join("pack-1234.pack"), vec![0; 100]).unwrap();
        std::fs::write(pack.join("tmp_pack_AbC123"), vec![0; 300]).unwrap();
        std::fs::write(pack.join("tmp_pack_XyZ789"), vec![0; 20]).unwrap();
        assert_eq!(incoming_bytes(dir.path()), 320, "only packs still arriving");
    }

    #[test]
    fn pointers() {
        let oid = "a".repeat(64);
        let p = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 12345\n");
        assert_eq!(parse_lfs_pointer(p.as_bytes()), Some((oid.clone(), 12345)));
        assert_eq!(parse_lfs_pointer(b"just a file"), None);
        assert_eq!(parse_lfs_pointer(p.replace("sha256:a", "sha256:Z").as_bytes()), None);

        let s = crate::read::tests::Scratch::new();
        s.write("a.txt", "text");
        s.write("big.bin", &p);
        let first = s.commit("first");
        let other = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n", "b".repeat(64));
        s.write("more.bin", &other);
        let second = s.commit("second");
        s.git(&["tag", "-a", "v2", "-m", "second"]);
        let file = s.git(&["rev-parse", "HEAD:a.txt"]);
        s.git(&["tag", "-a", "file", "-m", "a file", &file]);
        let tag = |name: &str| git2::Oid::from_str(&s.git(&["rev-parse", &format!("refs/tags/{name}")])).unwrap();
        let repo = s.open();
        assert_eq!(repo.lfs_pointers(&[(None, second)]).unwrap().len(), 2);
        assert_eq!(repo.lfs_pointers(&[(Some(first), second)]).unwrap(), [("b".repeat(64), 1)]);
        let unknown = git2::Oid::from_str(&"c".repeat(40)).unwrap();
        assert_eq!(repo.lfs_pointers(&[(Some(unknown), second)]).unwrap().len(), 2, "unknown old: everything");
        // Several new refs sharing trees, as on a first sync.
        let all = repo.lfs_pointers(&[(None, first), (None, second), (None, second)]).unwrap();
        assert_eq!(all, [("a".repeat(64), 12345), ("b".repeat(64), 1)]);
        // Annotated tags, as their commit; a tag of a file has no commit.
        assert_eq!(repo.lfs_pointers(&[(None, tag("v2"))]).unwrap().len(), 2);
        assert_eq!(repo.lfs_pointers(&[(Some(first), tag("v2"))]).unwrap(), [("b".repeat(64), 1)]);
        assert!(repo.lfs_pointers(&[(None, tag("file"))]).unwrap().is_empty());

        // Submodules (gitlinks to commits, here or not) bring none, also
        // where a file was or after a move.
        let gitlink = |commit: &str, path: &str| {
            s.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{commit},{path}")]);
        };
        let commit = |msg: &str| {
            s.git(&["commit", "-q", "-m", msg]);
            git2::Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap()
        };
        gitlink(&"1".repeat(40), "lib");
        gitlink(&first.to_string(), "self");
        s.git(&["rm", "-q", "--cached", "a.txt"]);
        gitlink(&"2".repeat(40), "a.txt");
        let third = commit("submodules");
        s.git(&["rm", "-q", "--cached", "lib"]);
        gitlink(&"1".repeat(40), "vendor/lib");
        let fourth = commit("moved");
        assert!(s.git(&["ls-tree", "-r", "HEAD"]).matches("160000 commit").count() == 3);
        let repo = s.open();
        assert!(repo.lfs_pointers(&[(Some(second), third)]).unwrap().is_empty());
        assert!(repo.lfs_pointers(&[(Some(third), fourth)]).unwrap().is_empty());
        assert_eq!(repo.lfs_pointers(&[(Some(first), fourth)]).unwrap(), [("b".repeat(64), 1)]);
        assert_eq!(repo.lfs_pointers(&[(None, fourth)]).unwrap().len(), 2);
    }

    #[test]
    fn pointers_in_history() {
        let pointer = |c: &str| format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n", c.repeat(64));
        let s = crate::read::tests::Scratch::new();
        // model.bin was "a", then "b", next to files that never change.
        s.write("docs/readme.txt", "text");
        s.write("model.bin", &pointer("a"));
        s.commit("first");
        s.write("model.bin", &pointer("b"));
        s.commit("second");
        // Only a tag reaches "c"; nothing reaches "d" any more.
        s.git(&["checkout", "-q", "-b", "side"]);
        s.write("art/logo.bin", &pointer("c"));
        s.commit("logo");
        s.git(&["tag", "v1"]);
        s.git(&["checkout", "-q", "-b", "gone", "main"]);
        s.write("model.bin", &pointer("d"));
        s.commit("dropped");
        s.git(&["checkout", "-q", "main"]);
        s.git(&["branch", "-q", "-D", "side", "gone"]);
        let found = s.open().lfs_pointers_in_history().unwrap();
        assert_eq!(found, ["a", "b", "c"].map(|c| (c.repeat(64), 1)));
        // A copy holds only what's reachable, so all its objects have the same.
        let copy = tempfile::tempdir().unwrap();
        crate::fork(&s.dir.path().join(".git"), &copy.path().join("fork.git")).unwrap();
        let copied = crate::GitRepo::open(&copy.path().join("fork.git")).unwrap().lfs_pointers_in_objects().unwrap();
        assert_eq!(copied, found);
        // Nothing to walk in an empty repository.
        assert!(crate::read::tests::Scratch::new().open().lfs_pointers_in_history().unwrap().is_empty());
        assert!(crate::read::tests::Scratch::new().open().lfs_pointers_in_objects().unwrap().is_empty());
    }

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
            assert!(mirror_fetch(&path, &remote, Duration::from_secs(10), None).is_err(), "{url}");
            assert!(!path.join("incoming.git").exists(), "{url}");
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
        use std::io::BufRead;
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
        mirror_fetch(&probe, &remote, limit, None).unwrap();
        let (pack, all) = pack_sizes(&probe);
        assert!(pack < all - 1, "{pack} {all}");

        // Room for the pack (so it's not stopped while it arrives), not for
        // its indexes: refused, keeping nothing, so the next try is too.
        let path = root.path().join("m.git");
        crate::create_bare(&path, "main").unwrap();
        for _ in 0..2 {
            let e = mirror_fetch(&path, &remote, limit, Some(all - 1)).unwrap_err();
            assert!(e.to_string().contains("larger than"), "{e}");
            assert!(matching_refs(&path, &["refs/*"]).unwrap().is_empty(), "no refs moved");
            assert_eq!(pack_sizes(&path), (0, 0), "no objects kept");
            assert!(!path.join("incoming.git").exists());
        }
        mirror_fetch(&path, &remote, limit, Some(all)).unwrap();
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
        let e = mirror_fetch(&path, &remote, Duration::from_secs(30), Some(1 << 20)).unwrap_err();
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
        mirror_fetch(&path, &remote, limit, None).unwrap();
        assert!(pack_sizes(&path).0 > 256 << 10);

        // The quarantine borrows the repository's objects, so git asks only
        // for what's new, and only that counts.
        s.write("a.txt", "a");
        let tip = s.commit("small");
        push();
        mirror_fetch(&path, &remote, limit, Some(64 << 10)).unwrap();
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
        mirror_fetch(&path, &remote, limit, None).unwrap();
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
        mirror_fetch(&path, &remote, limit, None).unwrap();
        assert_eq!(refs(&path, &mirrored), refs(&up, &mirrored));
        assert!(!refs(&path, &mirrored).contains_key(&cafe[..]), "deleted there too");
        assert_eq!(refs(&path, &mirrored)[&b"refs/heads/topic/next"[..]], second);
        assert_eq!(refs(&path, &["refs/pull/*/head"]).len(), 1, "left alone");
        let mirror = git2::Repository::open_bare(&path).unwrap();
        assert_eq!(mirror.find_reference("HEAD").unwrap().symbolic_target().unwrap(), Some("refs/heads/topic/next"));

        // Imports bring pull requests' heads too (and only the remote's).
        import_fetch(&path, &remote, limit, None).unwrap();
        let patterns = ["refs/heads/*", "refs/tags/*", "refs/pull/*/head"];
        assert_eq!(refs(&path, &patterns), refs(&up, &patterns));
        assert_eq!(refs(&path, &["refs/pull/*/head"])[&b"refs/pull/1/head"[..]], first);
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
