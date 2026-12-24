//! Mirrors against servers that are slow, silent or refuse things.

use std::process::{Command, Stdio};
use std::sync::Mutex;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as At, Request};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use keel_core::{Config, MirrorRemote, User};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;

/// Another server, with the git repository `/octo/engine.git`.
pub(crate) struct Elsewhere {
    pub root: tempfile::TempDir,
    pub url: String,
    serving: tokio::task::JoinHandle<()>,
}

impl Drop for Elsewhere {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

impl Elsewhere {
    /// `app` makes what it answers besides git, given its address.
    pub async fn start(app: impl FnOnce(&str) -> Router) -> Self {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = root.path().to_owned();
        let git = move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let root = served.clone();
            async move { tokio::task::spawn_blocking(move || git_http(&root, &method, &uri, &headers, &body)).await.unwrap() }
        };
        let app = app(&url).fallback(git);
        let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let server = Self { root, url, serving };
        std::fs::create_dir_all(server.root.path().join("work")).unwrap();
        std::fs::create_dir_all(server.root.path().join("octo")).unwrap();
        server.git(&["init", "-q", "-b", "main"]);
        server.git(&["init", "-q", "--bare", "-b", "main", "../octo/engine.git"]);
        server.git(&["-C", "../octo/engine.git", "config", "http.receivepack", "true"]);
        server
    }

    pub fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(self.root.path().join("work"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Octo")
            .env("GIT_AUTHOR_EMAIL", "octo@example.com")
            .env("GIT_COMMITTER_NAME", "Octo")
            .env("GIT_COMMITTER_EMAIL", "octo@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Commits these files, and has them in the repository. Returns the
    /// commit.
    pub fn publish(&self, files: &[(&str, &str)]) -> String {
        for (name, text) in files {
            std::fs::write(self.root.path().join("work").join(name), text).unwrap();
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "More"]);
        self.git(&["push", "-q", "--mirror", "../octo/engine.git"]);
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn remote(&self) -> MirrorRemote {
        MirrorRemote { url: format!("{}/octo/engine.git", self.url), username: "octo".into(), password: "s3cret".into() }
    }
}

/// What `git http-backend` answers for the repositories in `root`.
fn git_http(root: &Path, method: &Method, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Response {
    use std::io::Write;
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
    let mut cgi = Command::new("git")
        .arg("http-backend")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REQUEST_METHOD", method.as_str())
        .env("PATH_INFO", uri.path())
        .env("QUERY_STRING", uri.query().unwrap_or_default())
        .env("CONTENT_TYPE", header("content-type"))
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("HTTP_CONTENT_ENCODING", header("content-encoding"))
        .env("GIT_PROTOCOL", header("git-protocol"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _ = cgi.stdin.take().unwrap().write_all(body);
    let out = cgi.wait_with_output().unwrap().stdout;
    let Some(end) = out.windows(4).position(|w| w == b"\r\n\r\n") else { return StatusCode::NOT_FOUND.into_response() };
    let mut answer = Response::builder();
    for line in String::from_utf8_lossy(&out[..end]).lines() {
        let (name, value) = line.split_once(": ").unwrap();
        answer = match name {
            "Status" => answer.status(value[..3].parse::<u16>().unwrap()),
            name => answer.header(name, value),
        };
    }
    answer.body(Body::from(out[end + 4..].to_vec())).unwrap()
}

/// A server that takes connections and never says anything.
struct Silent {
    url: String,
    serving: tokio::task::JoinHandle<()>,
}

impl Silent {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let serving = tokio::spawn(async move {
            let mut connections = Vec::new();
            loop {
                connections.push(listener.accept().await.unwrap());
            }
        });
        Self { url, serving }
    }
}

impl Drop for Silent {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

/// A keel of its own, with the accounts ada (who has no limits) and bob.
pub(crate) async fn keel(dir: &Path, quota_bytes: Option<u64>) -> (Core, User, User) {
    let config = Config { data_dir: dir.join("data"), quota_bytes, webhook_allow_private: true, ..Config::default() };
    let core = Core::open(config).await.unwrap();
    let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
    let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
    (core, ada, bob)
}

pub(crate) async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let started = Instant::now();
    while !done().await {
        assert!(started.elapsed() < Duration::from_secs(30), "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A Git LFS file: its id, its size, and the pointer to it.
pub(crate) fn lfs_file(content: &[u8]) -> ((String, u64), String) {
    let oid = hex::encode(Sha256::digest(content));
    let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n", content.len());
    ((oid, content.len() as u64), pointer)
}

/// The LFS server of `/octo/engine.git`.
#[derive(Clone, Default)]
pub(crate) struct Large(Arc<Mutex<Store>>);

#[derive(Default)]
struct Store {
    files: HashMap<String, Vec<u8>>,
    /// What's done instead of giving or taking a file.
    odd: HashMap<String, Odd>,
    /// Batch requests are refused.
    refusing: bool,
    /// The requests, but for the address.
    asked: Vec<String>,
}

#[derive(Clone, Copy)]
enum Odd {
    /// It takes a while to begin with.
    Slow(Duration),
    /// It ends in the middle, without ending the answer.
    Half,
    /// It's as long as another file.
    Longer,
    Gone,
}

impl Large {
    pub fn add(&self, content: &[u8]) -> ((String, u64), String) {
        let (file, pointer) = lfs_file(content);
        self.0.lock().unwrap().files.insert(file.0.clone(), content.to_vec());
        (file, pointer)
    }

    /// What was asked for since the last time.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap().asked)
    }

    pub fn routes(&self, url: &str) -> Router {
        let (store, url) = (self.0.clone(), url.to_owned());
        let batch = move |headers: HeaderMap, body: String| {
            let mut store = store.lock().unwrap();
            store.asked.push("batch".into());
            assert_eq!(headers["authorization"], "Basic b2N0bzpzM2NyZXQ=");
            if store.refusing {
                return (StatusCode::BAD_GATEWAY, json!({ "message": "x".repeat(1000) }).to_string());
            }
            let body: Value = serde_json::from_str(&body).unwrap();
            let action = |oid: &str| json!({ "href": format!("{url}/files/{oid}?key=s3cret"), "header": { "X-Key": "k" } });
            let objects: Vec<Value> = body["objects"].as_array().unwrap().iter().map(|o| {
                let oid = o["oid"].as_str().unwrap();
                let there = store.files.contains_key(oid);
                match body["operation"].as_str().unwrap() {
                    "download" if there => json!({ "oid": oid, "actions": { "download": action(oid) } }),
                    "download" => json!({ "oid": oid, "error": { "code": 404, "message": "No such file" } }),
                    _ if there => json!({ "oid": oid }),
                    _ => json!({ "oid": oid, "actions": { "upload": action(oid), "verify": { "href": format!("{url}/verify") } } }),
                }
            }).collect();
            (StatusCode::OK, json!({ "objects": objects }).to_string())
        };
        let store = self.0.clone();
        let give = async move |At(oid): At<String>, headers: HeaderMap| {
            assert_eq!(headers["x-key"], "k");
            let (content, odd) = {
                let mut store = store.lock().unwrap();
                store.asked.push(oid[..4].to_owned());
                (store.files[&oid].clone(), store.odd.get(&oid).copied())
            };
            match odd {
                None => content.into_response(),
                Some(Odd::Slow(time)) => {
                    tokio::time::sleep(time).await;
                    content.into_response()
                }
                Some(Odd::Half) => {
                    let half = futures_util::stream::iter([Ok::<_, std::io::Error>(content[..content.len() / 2].to_vec())]);
                    Body::from_stream(half.chain(futures_util::stream::pending())).into_response()
                }
                Some(Odd::Longer) => [content, vec![b'x'; 1000]].concat().into_response(),
                Some(Odd::Gone) => StatusCode::GONE.into_response(),
            }
        };
        let store = self.0.clone();
        let take = async move |At(oid): At<String>, request: Request| {
            let odd = store.lock().unwrap().odd.get(&oid).copied();
            if odd.is_some() {
                // Without reading any of it.
                std::future::pending::<()>().await;
            }
            let content = axum::body::to_bytes(request.into_body(), usize::MAX).await.unwrap();
            let mut store = store.lock().unwrap();
            store.asked.push(format!("put {}", &oid[..4]));
            store.files.insert(oid, content.to_vec());
        };
        let store = self.0.clone();
        let verify = async move |body: String| {
            let body: Value = serde_json::from_str(&body).unwrap();
            store.lock().unwrap().asked.push(format!("verify {} {}", &body["oid"].as_str().unwrap()[..4], body["size"]));
        };
        Router::new()
            .route("/octo/engine.git/info/lfs/objects/batch", post(async move |headers: HeaderMap, body: String| batch(headers, body)))
            .route("/files/{oid}", get(give).put(take))
            .route("/verify", post(verify))
            .layer(axum::extract::DefaultBodyLimit::disable())
    }
}

use futures_util::StreamExt;

#[tokio::test]
async fn large_files_that_make_trouble() {
    let large = Large::default();
    let there = Elsewhere::start(|url| large.routes(url)).await;
    let (core, ada, _) = keel(there.root.path(), None).await;
    let client = client(&core.config.outbound());
    let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
    let files: Vec<_> = (0..7).map(|n| large.add(format!("file {n}").repeat(100).as_bytes()).0).collect();
    let unknown = lfs_file(b"unknown").0;
    let short = |file: &(String, u64)| file.0[..4].to_owned();
    let clock = Clock::start();
    let get = async |wanted: &[(String, u64)], clock: &Clock| lfs::download(&core, &client, repo.id, &there.remote(), wanted, clock).await;

    {
        let mut store = large.0.lock().unwrap();
        store.odd.insert(files[1].0.clone(), Odd::Gone);
        store.odd.insert(files[2].0.clone(), Odd::Half);
        store.odd.insert(files[3].0.clone(), Odd::Longer);
    }
    let wanted = [files[..5].to_vec(), vec![unknown.clone()]].concat();
    let started = Instant::now();
    let got = get(&wanted, &clock).await;
    assert!(started.elapsed() < Duration::from_secs(20), "it waited for the one that doesn't end");
    assert_eq!(got.missing, [files[1].clone(), files[2].clone(), files[3].clone(), unknown.clone()]);
    let problem = got.problem.unwrap();
    assert!(problem == format!("4 Git LFS files couldn't be downloaded; first: {}: the server answered 410 Gone", files[1].0), "{problem}");
    assert!(!got.unfinished && !problem.contains("s3cret"));
    for (n, why) in [(2, "the server stopped sending"), (3, "it's larger than announced")] {
        let got = get(&files[n..=n], &clock).await;
        assert_eq!(got.problem.unwrap(), format!("a Git LFS file couldn't be downloaded: {}: {why}", files[n].0));
    }
    let problem = get(std::slice::from_ref(&unknown), &clock).await.problem.unwrap();
    assert_eq!(problem, format!("a Git LFS file couldn't be downloaded: {}: No such file", unknown.0));
    for n in [0, 4] {
        assert_eq!(std::fs::read(core.lfs_path(&files[n].0)).unwrap().len() as u64, files[n].1);
    }
    assert!(std::fs::read_dir(core.lfs_tmp_dir()).unwrap().next().is_none(), "nothing is left lying around");

    // The time is up while the first one is on its way: it still arrives.
    large.0.lock().unwrap().odd.insert(files[5].0.clone(), Odd::Slow(Duration::from_millis(1500)));
    large.asked();
    let got = get(&[files[5].clone(), files[6].clone()], &Clock::of(Duration::from_millis(1400))).await;
    assert_eq!((got.missing.as_slice(), got.problem.as_deref(), got.unfinished), (&files[6..], None, true));
    assert_eq!(large.asked(), ["batch".to_owned(), short(&files[5])]);

    // A server that refuses everything isn't asked thousands of times.
    large.0.lock().unwrap().refusing = true;
    let many: Vec<_> = (0..1000).map(|n: u32| lfs_file(&n.to_le_bytes()).0).collect();
    let got = get(&many, &clock).await;
    assert_eq!(large.asked().len(), 3);
    assert_eq!((got.missing.len(), &got.missing[0], &got.missing[700]), (1000, &many[300], &many[0]), "the others come first next time");
    let problem = got.problem.unwrap();
    assert!(problem.starts_with("1000 Git LFS files couldn't be downloaded; first: the server said: xxx") && problem.len() < 500, "{problem}");
}

#[tokio::test]
async fn files_there_is_no_room_for() {
    let large = Large::default();
    let there = Elsewhere::start(|url| large.routes(url)).await;
    let (core, _, bob) = keel(there.root.path(), Some(2 << 20)).await;
    let client = client(&core.config.outbound());
    let repo = core.create_repo(&bob, "engine", "", false).await.unwrap();
    let big = large.add(&vec![1; 3 << 20]).0;
    let small: Vec<_> = (0..3).map(|n| large.add(&[n; 100]).0).collect();
    let wanted = [vec![big.clone()], small.clone()].concat();
    let clock = Clock::start();
    let get = async |wanted: &[(String, u64)]| lfs::download(&core, &client, repo.id, &there.remote(), wanted, &clock).await;
    let got = get(&wanted).await;
    let problem = got.problem.unwrap();
    assert!(problem.starts_with("4 Git LFS files couldn't be downloaded; first: bob is out of storage"), "{problem}");
    assert_eq!(large.asked(), ["batch"], "nothing was fetched in vain");
    // The next time, the others come first.
    assert_eq!(got.missing, [small.clone(), vec![big.clone()]].concat());
    let got = get(&got.missing).await;
    assert_eq!(got.missing, [big]);
    assert!(got.problem.unwrap().starts_with("a Git LFS file couldn't be downloaded: bob is out of storage"));
    assert!(small.iter().all(|(oid, _)| core.lfs_path(oid).is_file()));
}

#[tokio::test]
async fn mirrors_that_take_more_than_one_turn() {
    let large = Large::default();
    let there = Elsewhere::start(|url| large.routes(url)).await;
    let (file, pointer) = large.add(b"one");
    let tip = there.publish(&[("a.bin", &pointer)]);
    let (core, ada, _) = keel(there.root.path(), None).await;
    let client = client(&core.config.outbound());
    let remote = there.remote();
    let mirror = core.create_mirror(&ada, "m", "", false, &remote.url, &remote.username, &remote.password, 3600).await.unwrap();
    let claimed = async || core.claim_mirror(&[]).await.unwrap().map(|(repo, _)| repo);
    let state = async || {
        let m = core.mirror(mirror.id).await.unwrap().unwrap();
        assert!(!m.failed());
        (m.lfs_missing, m.last_error, m.synced_at.is_some())
    };
    assert_eq!(claimed().await, Some(mirror.id));
    assert_eq!(claimed().await, None);
    pull_within(&core, &client, mirror.id, &Clock::of(Duration::ZERO)).await;
    assert_eq!(core.ref_snapshot(mirror.id).await.unwrap()["refs/heads/main"].to_string(), tip);
    // It goes on soon, not in an hour.
    assert_eq!(state().await, (1, None, true));
    assert_eq!(claimed().await, Some(mirror.id));
    // It has what's there, and says what isn't.
    large.0.lock().unwrap().odd.insert(file.0.clone(), Odd::Gone);
    pull(&core, &client, mirror.id).await;
    let gone = format!("Synced, but a Git LFS file couldn't be downloaded: {}: the server answered 410 Gone", file.0);
    assert_eq!(state().await, (1, Some(gone), true));
    large.0.lock().unwrap().odd.clear();
    core.request_mirror_sync(mirror.id).await.unwrap();
    assert_eq!(claimed().await, Some(mirror.id));
    pull(&core, &client, mirror.id).await;
    assert_eq!(state().await, (0, None, true));
    assert_eq!(claimed().await, None);
    assert!(core.lfs_path(&file.0).is_file());

    // And pushing: the large files, then the commits.
    let copies = Large::default();
    let backup = Elsewhere::start(|url| copies.routes(url)).await;
    let id = core.add_push_mirror(mirror.id, &backup.remote().url, "octo", "s3cret").await.unwrap();
    let claimed = async || core.claim_push_mirror(&[]).await.unwrap().map(|(id, repo, _)| (id, repo));
    let state = async || {
        let m = core.push_mirrors(mirror.id).await.unwrap().remove(0);
        (m.pending, m.last_error, m.pushed_at.is_some())
    };
    assert_eq!(claimed().await, Some((id, mirror.id)));
    push_within(&core, &client, id, mirror.id, &Clock::of(Duration::ZERO)).await;
    assert_eq!(state().await, (true, None, false));
    // (Not over HTTP: the server is on this thread.)
    let pushed = || backup.git(&["-C", "../octo/engine.git", "for-each-ref", "--format=%(refname) %(objectname)"]);
    assert_eq!(pushed(), "");
    assert_eq!(claimed().await, Some((id, mirror.id)));
    push(&core, &client, id, mirror.id).await;
    assert_eq!(state().await, (false, None, true));
    assert_eq!(pushed(), format!("refs/heads/main {tip}"));
    let oid = &file.0[..4];
    assert_eq!(copies.asked(), ["batch".to_owned(), format!("put {oid}"), format!("verify {oid} 3")]);
    assert_eq!(copies.0.lock().unwrap().files[&file.0], b"one");
}

#[tokio::test]
async fn uploads_that_stand_still() {
    let large = Large::default();
    let there = Elsewhere::start(|url| large.routes(url)).await;
    let (core, ada, _) = keel(there.root.path(), None).await;
    let client = client(&core.config.outbound());
    let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
    let id = core.add_push_mirror(repo.id, &there.remote().url, "octo", "s3cret").await.unwrap();
    // Far more than a connection holds.
    let file = ("ab".repeat(32), 256 << 20);
    let path = core.lfs_path(&file.0);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::File::create(&path).unwrap().set_len(file.1).unwrap();
    large.0.lock().unwrap().odd.insert(file.0.clone(), Odd::Gone);
    let started = Instant::now();
    let put = async || lfs::upload(&core, &client, id, &there.remote(), std::slice::from_ref(&file), &Clock::start()).await;
    assert_eq!(put().await, Err(format!("uploading {}: the server stopped taking it", file.0)));
    assert!(started.elapsed() < Duration::from_secs(20));
    // Nor is anything sent once the mirror was removed.
    core.delete_push_mirror(repo.id, id).await.unwrap();
    assert_eq!(put().await, Err("the mirror was removed or changed meanwhile".into()));
}

/// Servers that don't answer hold up nobody but the account that asked them.
#[tokio::test]
async fn others_go_on() {
    let silent = Silent::start().await;
    let there = Elsewhere::start(|url| Large::default().routes(url)).await;
    let tip = there.publish(&[("a.txt", "a")]);
    let (core, ada, bob) = keel(there.root.path(), None).await;
    let url = there.remote().url;
    let mirror = async |owner: &User, name: &str, url: &str| core.create_mirror(owner, name, "", false, url, "", "", 3600).await.unwrap().id;
    let [_, waits] = [mirror(&ada, "m1", &format!("{}/x.git", silent.url)).await, mirror(&ada, "m2", &url).await];
    let source = |url: &str| keel_core::import_source(&format!("{url}/octo/engine")).unwrap();
    let only_git = keel_core::ImportOptions { issues: false, releases: false, wiki: false };
    let stuck = core.create_import(&ada, &ada, "i1", "", false, &source(&silent.url), "", only_git).await.unwrap().id;
    let to = core.create_repo(&ada, "to", "", false).await.unwrap().id;
    core.add_push_mirror(to, &format!("{}/y.git", silent.url), "", "").await.unwrap();
    start(core.clone());
    until("the import didn't start", async || core.import(stuck).await.unwrap().unwrap().status == "running").await;

    let theirs = mirror(&bob, "m", &url).await;
    let imported = core.create_import(&bob, &bob, "i", "", false, &source(&there.url), "", only_git).await.unwrap().id;
    let has_it = async |repo: i64| core.ref_snapshot(repo).await.unwrap().get("refs/heads/main").is_some_and(|id| id.to_string() == tip);
    until("bob's mirror didn't sync", async || has_it(theirs).await).await;
    until("bob's import didn't end", async || core.import(imported).await.unwrap().unwrap().status == "done").await;
    assert!(has_it(imported).await);
    // Ada's other mirror has its turn once the first one ends.
    assert!(!has_it(waits).await);
    drop(silent);
    until("ada's mirror didn't sync", async || has_it(waits).await).await;
    until("ada's import didn't end", async || core.import(stuck).await.unwrap().unwrap().status == "failed").await;
}

/// Somebody with many mirrors that are overdue doesn't keep the others from
/// having their turn.
#[tokio::test]
async fn everybody_has_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (core, ada, bob) = keel(dir.path(), None).await;
    let mirror = async |owner: &User, name: &str| {
        core.create_mirror(owner, name, "", false, "http://127.0.0.1:9/x.git", "", "", 3600).await.unwrap().id
    };
    let mut hers = Vec::new();
    for name in ["m1", "m2", "m3"] {
        hers.push(mirror(&ada, name).await);
    }
    // His is due after hers.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let his = mirror(&bob, "m").await;
    let mut served = Vec::new();
    let mut next = async |busy: &[i64]| {
        let job = next_job(Queue::Pulls, &core, busy, &mut served).await.unwrap();
        job.map(|(account, job)| match job {
            Job::Pull(repo) => (account, repo),
            job => panic!("{job:?}"),
        })
    };
    let first = next(&[]).await.unwrap();
    assert_eq!(first.0, ada.id);
    assert_eq!(next(&[]).await, Some((bob.id, his)));
    assert_eq!(next(&[ada.id]).await, None, "not two at once");
    let others = [next(&[]).await.unwrap(), next(&[]).await.unwrap()];
    assert_eq!(next(&[]).await, None);
    hers.retain(|repo| *repo != first.1);
    assert_eq!(others.map(|(_, repo)| repo).to_vec(), hers);
}

#[test]
fn time_limits() {
    assert_eq!(time_for(0), Duration::from_secs(300));
    assert_eq!(time_for(1 << 30), Duration::from_secs(300 + 4096));
    let clock = Clock::of(Duration::ZERO);
    assert!(clock.is_up());
    clock.stored(5 << 20);
    assert!(!clock.is_up(), "files are worth their time");
}
