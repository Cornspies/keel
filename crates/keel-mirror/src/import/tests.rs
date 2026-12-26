use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use keel_core::ImportOptions;
use serde_json::{Value, json};

use super::*;
use crate::tests::{Elsewhere, Large, keel};

const WEB: &str = "https://github.com";

fn from<T: DeserializeOwned>(json: serde_json::Value) -> T {
    serde_json::from_value(json).unwrap()
}

#[test]
fn token_only_to_the_source() {
    let client = reqwest::Client::new();
    let api = |service, base: &str| Api {
        client: &client,
        service,
        base: base.into(),
        token: "t0ken".into(),
        outbound: Default::default(),
        read: AtomicU64::new(0),
    };
    let auth = |api: &Api, url: &str| api.request(url, "*/*").unwrap().build().unwrap().headers().contains_key("Authorization");
    let gitea = api(ImportService::Gitea, "https://gitea.example/api/v1/repos/octo/engine");
    assert!(auth(&gitea, "https://gitea.example/api/v1/repos/octo/engine/issues"));
    assert!(auth(&gitea, "https://gitea.example/attachments/1"));
    assert!(!auth(&gitea, "https://evil.example/attachments/1"));
    assert!(!auth(&gitea, "http://gitea.example/attachments/1"));
    let github = api(ImportService::GitHub, "https://api.github.com/repos/octo/engine");
    assert!(auth(&github, "https://api.github.com/repos/octo/engine/releases/assets/1"));
    assert!(!auth(&github, "https://objects.example/x"));
    // One kind of content is asked for, not two.
    let request = github.request("https://api.github.com/x", "application/octet-stream").unwrap().build().unwrap();
    assert_eq!(request.headers().get_all("Accept").iter().collect::<Vec<_>>(), ["application/octet-stream"]);
}

#[test]
fn links_to_the_next_page() {
    let first = r#"<https://api.github.com/repositories/1/issues?after=Y3Vyc29yOnYyOpK5,x%3D&page=2>; rel="next", <https://api.github.com/x?page=9>; rel="last""#;
    assert_eq!(next_link(first), Some("https://api.github.com/repositories/1/issues?after=Y3Vyc29yOnYyOpK5,x%3D&page=2"));
    assert_eq!(next_link(r#"<https://a/?page=1>; rel="prev", <https://a/?page=3>; title="x"; rel=next"#), Some("https://a/?page=3"));
    for last in [r#"<https://a/?page=1>; rel="prev", <https://a/?page=1>; rel="first""#, "", "<https://a", "next"] {
        assert_eq!(next_link(last), None, "{last}");
    }
}

#[test]
fn authors_are_on_the_source() {
    let author = |login: &str, html_url: &str| super::author(Some(Person { login: login.into(), html_url: html_url.into() }), WEB);
    assert_eq!(author("octocat", "https://github.com/octocat"), "https://github.com/octocat");
    assert_eq!(author("dependabot[bot]", "https://github.com/apps/dependabot"), "https://github.com/apps/dependabot");
    assert_eq!(author("dependabot[bot]", ""), "https://github.com/dependabot[bot]");
    // Whoever has that name here didn't write it.
    for elsewhere in ["https://git.example/ada", "https://github.com.example/ada", "https://github.com@git.example/ada", "javascript:alert(1)", "/ada", "https://github.com/"] {
        assert_eq!(author("ada", elsewhere), "https://github.com/ada", "{elsewhere}");
    }
    for odd in ["", "ada lovelace", "a/b", "ada@git.example", "<b>", &"a".repeat(101)] {
        assert_eq!(author(odd, ""), "https://github.com/ghost", "{odd}");
    }
    assert_eq!(super::author(None, WEB), "https://github.com/ghost");
    let port = "http://127.0.0.1:3000";
    let elsewhere = Person { login: "x".into(), html_url: "http://127.0.0.1/ada?tab=stars#top".into() };
    assert_eq!(super::author(Some(elsewhere), port), "http://127.0.0.1:3000/ada");
}

#[test]
fn github_json() {
    let pull = json!({
        "number": 5, "title": "Speed up", "body": null, "state": "closed",
        "user": { "login": "octocat", "html_url": "https://github.com/octocat" },
        "created_at": "2024-01-02T03:04:05Z", "updated_at": "2024-01-03T00:00:00Z", "closed_at": "2024-01-03T00:00:00Z",
        "merged_at": "2024-01-03T00:00:00Z", "merge_commit_sha": "abc", "draft": false,
        "base": { "ref": "main", "sha": "12".repeat(20), "repo": { "id": 1 } }, "head": { "ref": "fast", "sha": "def", "repo": { "id": 1 } },
        "labels": [{ "name": "perf", "color": "ededed" }], "milestone": { "title": "v1", "number": 1 },
    });
    let i = from::<Conversation>(pull.clone()).into_issue(true, WEB).unwrap();
    assert_eq!((i.state.as_str(), i.created_at, i.body.as_str()), ("merged", 1_704_164_645, ""));
    assert_eq!(i.author, "https://github.com/octocat");
    assert_eq!((&i.labels, i.milestone.as_deref()), (&vec!["perf".to_owned()], Some("v1")));
    let p = i.pull.unwrap();
    assert_eq!((p.base_ref.as_str(), p.head_ref.as_str(), p.from_fork, p.draft), ("main", "fast", false, false));
    assert_eq!((p.head_commit.as_deref(), p.merge_commit.as_deref()), (Some("def"), Some("abc")));
    assert_eq!((p.merge_base, p.base_commit), (None, Some("12".repeat(20))));
    // Its branch can be in a fork, also one that's gone.
    for fork in [json!({ "id": 2 }), json!(null)] {
        let mut elsewhere = pull.clone();
        elsewhere["head"]["repo"] = fork;
        assert!(from::<Conversation>(elsewhere).into_issue(true, WEB).unwrap().pull.unwrap().from_fork);
    }
    // One that wasn't merged has a commit, too, which merging it would
    // make.
    let mut open = pull.clone();
    (open["merged_at"], open["state"], open["draft"]) = (json!(null), json!("open"), json!(true));
    let i = from::<Conversation>(open).into_issue(true, WEB).unwrap();
    assert_eq!(i.state, "open");
    let p = i.pull.unwrap();
    assert_eq!((p.merge_commit, p.merged_at, p.draft), (None, None, true));

    // In the list of issues, there's less about a pull request.
    let mut listed = pull;
    for only_there in ["merged_at", "merge_commit_sha", "base", "head"] {
        listed.as_object_mut().unwrap().remove(only_there);
    }
    listed["pull_request"] = json!({ "url": "https://api.github.com/x", "merged_at": "2024-01-03T00:00:00Z" });
    let i = from::<Conversation>(listed).into_issue(false, WEB).unwrap();
    assert_eq!((i.state.as_str(), i.pull.unwrap().head_ref.as_str()), ("merged", ""));

    let plain = json!({ "number": 6, "title": "Bug", "state": "open", "user": null, "labels": null, "milestone": null,
        "created_at": "2024-01-04T00:00:00+02:00" });
    let i = from::<Conversation>(plain).into_issue(false, WEB).unwrap();
    assert!(i.pull.is_none() && i.milestone.is_none() && i.labels.is_empty());
    assert_eq!((i.author.as_str(), i.created_at), ("https://github.com/ghost", 1_704_319_200));
    for number in [json!(0), json!(-1), json!(null), json!(i64::MAX)] {
        assert!(from::<Conversation>(json!({ "number": number })).into_issue(false, WEB).is_none(), "{number}");
    }

    let c = json!({ "issue_url": "https://api.github.com/repos/a/b/issues/6", "body": "Me too",
        "user": { "login": "hubot" }, "created_at": "2024-01-05T00:00:00Z" });
    let c = from::<Remark>(c).into_comment(WEB).unwrap();
    assert_eq!((c.issue_number, c.author.as_str(), c.updated_at), (6, "https://github.com/hubot", c.created_at));
    let review = |state: &str, body: &str| {
        let r = json!({ "state": state, "body": body, "user": { "login": "a" }, "commit_id": "def",
            "submitted_at": "2024-01-05T00:00:00Z" });
        from::<Remark>(r).into_review(5, WEB)
    };
    let r = review("APPROVED", "").unwrap();
    assert_eq!((r.kind.as_str(), r.commit_id.as_deref(), r.issue_number), ("approved", Some("def"), 5));
    assert_eq!(review("COMMENTED", "Hm").unwrap().kind, "comment");
    assert!(review("COMMENTED", " ").is_none() && review("PENDING", "x").is_none() && review("DISMISSED", "x").is_none());
}

#[test]
fn comments_on_lines() {
    let comment = |hunk: &str| {
        let c = json!({ "pull_request_url": "https://api.github.com/repos/a/b/pulls/5", "path": "src/a.rs",
            "line": 3, "diff_hunk": hunk, "body": "Why?", "user": { "login": "a" }, "created_at": "2024-01-05T00:00:00Z" });
        from::<Remark>(c).into_line_comment(WEB).unwrap()
    };
    let c = comment("@@ -1,3 +1,3 @@\n a\n-b\n+c");
    assert_eq!(c.issue_number, 5);
    assert_eq!(c.body, "**`src/a.rs`** line 3:\n\n```diff\n@@ -1,3 +1,3 @@\n a\n-b\n+c\n```\n\nWhy?");
    // What's quoted doesn't end the quote.
    let c = comment(" 1\n ```\n ````\n+4\n+5");
    assert_eq!(c.body, "**`src/a.rs`** line 3:\n\n`````diff\n ```\n ````\n+4\n+5\n`````\n\nWhy?");
    // Nor is there more than somebody wants to read, or than is quick to find.
    let c = comment(&format!("{}{}\n+é{}", "\n".repeat(1_000_000), "`".repeat(1_000_000), "é".repeat(600)));
    let fence = "`".repeat(501);
    assert_eq!(c.body, format!("**`src/a.rs`** line 3:\n\n{fence}diff\n\n\n{}…\n+{}…\n{fence}\n\nWhy?", "`".repeat(500), "é".repeat(499)));
    let old = json!({ "pull_request_url": "https://x/pulls/5", "path": "a", "line": null, "body": "b" });
    assert_eq!(from::<Remark>(old).into_line_comment(WEB).unwrap().body, "**`a`**:\n\n```diff\n\n```\n\nb");
}

#[test]
fn gitea_json() {
    // Gitea: colors without "#", pull request comments by their page.
    let label: ImportedLabel = from::<Label>(json!({ "name": "bug", "color": "ee0701", "description": "x" })).into();
    assert_eq!(label.color, "ee0701");
    let web = "https://codeberg.org";
    let c = json!({ "issue_url": "", "pull_request_url": "https://codeberg.org/a/b/pulls/9", "body": "ok",
        "user": { "login": "ada", "html_url": "https://codeberg.org/ada" }, "created_at": "2024-01-05T00:00:00Z" });
    let c = from::<Remark>(c).into_comment(web).unwrap();
    assert_eq!((c.issue_number, c.author.as_str()), (9, "https://codeberg.org/ada"));
    let r = json!({ "state": "REQUEST_CHANGES", "body": "No", "user": { "login": "ada" }, "submitted_at": "2024-01-05T00:00:00Z" });
    assert_eq!(from::<Remark>(r).into_review(9, web).unwrap().kind, "changes_requested");
    let m = json!({ "title": "v1", "state": "closed", "due_on": null, "closed_at": "2024-01-05T00:00:00Z" });
    let m: ImportedMilestone = from::<Milestone>(m).into();
    assert!(m.closed && m.due_on.is_none() && m.closed_at.is_some());
    let issue = json!({ "number": 3, "title": "t", "state": "open", "pull_request": null, "repository": { "id": 1 } });
    assert!(from::<Conversation>(issue).into_issue(false, web).unwrap().pull.is_none());
    let pull = from::<Conversation>(json!({ "number": 4, "merge_base": "abc", "base": { "sha": "" } })).into_issue(true, web).unwrap().pull.unwrap();
    assert_eq!((pull.merge_base.as_deref(), pull.base_commit), (Some("abc"), None));
    for (base, head, from_fork) in [
        (json!({ "repo_id": 7, "repo": { "id": 7 } }), json!({ "repo_id": 7, "repo": { "id": 7 } }), false),
        (json!({ "repo_id": 7 }), json!({ "repo_id": 7, "repo": null }), false),
        (json!({ "repo_id": 7, "repo": { "id": 7 } }), json!({ "repo_id": 8, "repo": { "id": 8 } }), true),
        (json!({ "repo_id": 7, "repo": { "id": 7 } }), json!({ "repo_id": -1, "repo": null }), true),
        // Nobody knows.
        (json!({}), json!({}), true),
    ] {
        let pull = json!({ "number": 4, "title": "t", "state": "open", "base": base, "head": head });
        assert_eq!(from::<Conversation>(pull.clone()).into_issue(true, web).unwrap().pull.unwrap().from_fork, from_fork, "{pull}");
    }
}

/// What a server's API was asked for, as the paths and queries after the
/// repository's.
type Asked = Arc<Mutex<Vec<String>>>;

const AT: &str = "2024-01-02T03:04:05Z";

fn minute(n: u32) -> String {
    format!("2024-01-05T00:{n:02}:00Z")
}

/// The lists of `octo/engine`, with addresses at `web`.
fn lists(web: &str) -> HashMap<String, Vec<Value>> {
    let user = |login: &str| json!({ "login": login, "html_url": format!("{web}/{login}") });
    let conversation = |number: u32, title: &str| {
        json!({ "number": number, "title": title, "body": format!("Body of {number}"), "state": "open", "user": user("octo"),
            "created_at": minute(number), "updated_at": minute(number), "labels": [{ "name": "bug" }], "milestone": { "title": "v1" } })
    };
    let pull = |number: u32, merged: Option<&str>| {
        let mut pull = conversation(number, "A pull request");
        pull["base"] = json!({ "ref": "main", "repo": { "id": 1 } });
        // The last one is from the `main` of a fork.
        pull["head"] = match number {
            5 => json!({ "ref": "main", "sha": "", "repo": { "id": 2 } }),
            _ => json!({ "ref": format!("branch-{number}"), "sha": "", "repo": { "id": 1 } }),
        };
        pull["merged_at"] = json!(merged);
        pull
    };
    let comment = |number: u32, at: u32| {
        json!({ "issue_url": format!("{web}/octo/engine/issues/{number}"), "body": format!("Comment {at}"), "user": user("hubot"), "created_at": minute(at) })
    };
    let review = |at: u32| json!({ "state": "APPROVED", "body": format!("Review {at}"), "user": user("ada"), "submitted_at": minute(at) });
    let file = |name: &str, size: u32| {
        json!({ "name": name, "size": size, "content_type": "text/plain", "browser_download_url": format!("{web}/dl/{name}") })
    };
    let label = |n: u32| json!({ "name": if n == 0 { "bug".into() } else { format!("label {n}") }, "color": "ee0701" });
    HashMap::from([
        ("labels".into(), (0..5).map(label).collect()),
        ("milestones".into(), vec![json!({ "title": "v1", "state": "open", "created_at": AT })]),
        ("pulls".into(), vec![pull(2, Some(AT)), pull(4, None), pull(5, None)]),
        ("issues".into(), vec![conversation(1, "First"), conversation(3, "Third"), conversation(6, "Sixth")]),
        // Not in order, and one is about nothing.
        ("issues/comments".into(), vec![comment(1, 30), comment(1, 10), comment(2, 20), comment(9, 1), comment(1, 40)]),
        ("pulls/2/reviews".into(), vec![review(25), review(15)]),
        ("releases".into(), vec![
            json!({ "tag_name": "v2", "name": "Two", "body": "Notes", "author": user("octo"), "created_at": minute(50),
                "published_at": minute(50), "assets": [file("two.txt", 6), file("gone.txt", 6), file("big.txt", 2_000_000)] }),
            json!({ "tag_name": "v1", "name": "One", "author": user("octo"), "created_at": minute(40), "published_at": minute(40), "assets": [] }),
        ]),
    ])
}

/// Like a Gitea that has two items on a page at most. How it says whether
/// there's another differs from list to list.
fn gitea(web: &str, asked: &Asked) -> Router {
    let (lists, asked) = (lists(web), asked.clone());
    let list = async move |Path(name): Path<String>, Query(q): Query<HashMap<String, String>>, uri: Uri, headers: HeaderMap| -> Response {
        assert_eq!(headers["authorization"], "token t0ken");
        asked.lock().unwrap().push(format!("{name}?{}", uri.query().unwrap_or_default()));
        if name == "pulls/4/reviews" {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        // Switched off.
        let Some(list) = lists.get(&name) else { return StatusCode::NOT_FOUND.into_response() };
        let page: usize = q["page"].parse().unwrap();
        let items: Vec<&Value> = list.iter().skip(2 * (page - 1)).take(2).collect();
        let mut answer = json!(items).to_string().into_response();
        let headers = answer.headers_mut();
        match name.as_str() {
            "issues/comments" => {}
            // Its configuration has another address.
            "pulls" => {
                let next = if page * 2 < list.len() { r#"<http://localhost:1/x?page=2>; rel="next""# } else { r#"<http://localhost:1/x>; rel="prev""# };
                headers.insert("link", HeaderValue::from_static(next));
            }
            _ => {
                headers.insert("x-total-count", list.len().into());
            }
        }
        answer
    };
    let file = async move |Path(name): Path<String>| match name.as_str() {
        "two.txt" => "second".into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    };
    Router::new()
        .route("/api/v1/repos/octo/engine", get(async || "{}"))
        .route("/api/v1/repos/octo/engine/{*list}", get(list))
        .route("/dl/{name}", get(file))
}

/// Starts to import `octo/engine` from `there`, whose API is that of `api`.
async fn importing<'a>(core: &'a Core, client: &'a reqwest::Client, by: &User, there: &Elsewhere, clock: Clock) -> Importing<'a> {
    let source = keel_core::import_source(&format!("{}/octo/engine", there.url)).unwrap();
    let all = ImportOptions { issues: true, releases: true, wiki: true };
    let repo = core.create_import(by, by, "engine", "", false, &source, "t0ken", all).await.unwrap();
    let Ok(importing) = Importing::start(core, client, repo.id, clock).await else { panic!("it didn't start") };
    importing
}

/// The comments and reviews of an issue, as they are shown.
async fn comments(core: &Core, repo_id: i64, number: i64) -> Vec<String> {
    let issue = core.issue(repo_id, number).await.unwrap().unwrap();
    core.timeline(issue.id, None).await.unwrap().entries.into_iter().map(|e| e.comment.body).collect()
}

#[tokio::test]
async fn everything_from_a_gitea() {
    let (asked, large) = (Asked::default(), Large::default());
    let there = Elsewhere::start(|url| gitea(url, &asked).merge(large.routes(url))).await;
    let (file, pointer) = large.add(b"large");
    there.git(&["config", "tag.gpgsign", "false"]);
    let tip = there.publish(&[("large.bin", &pointer)]);
    there.git(&["commit", "-q", "--allow-empty", "-m", "In a fork"]);
    let in_fork = there.git(&["rev-parse", "HEAD"]);
    there.git(&["push", "-q", "../octo/engine.git", "HEAD:refs/pull/2/head", "HEAD:refs/pull/5/head"]);
    let (core, _, bob) = keel(there.root.path(), None).await;
    let client = crate::client(&core.config.outbound());
    // The LFS server wants other credentials than those of imports.
    let mut importing = importing(&core, &client, &bob, &there, Clock::start()).await;
    importing.remote = there.remote();
    let repo = importing.repo.clone();
    let problems = importing.run().await.unwrap();
    assert_eq!(
        problems,
        "Imported, but: Gitea answered 500 for /pulls/4/reviews. gone.txt of v2 couldn't be downloaded: the server answered 404 Not Found. \
         big.txt of v2 couldn't be downloaded: the server answered 404 Not Found."
    );
    assert_eq!(core.ref_snapshot(repo.id).await.unwrap()["refs/heads/main"].to_string(), tip);
    assert!(core.lfs_path(&file.0).is_file());

    let labels = core.labels(repo.id).await.unwrap();
    assert!(["bug", "label 1", "label 4"].iter().all(|name| labels.iter().any(|l| l.name == *name)));
    let issue = core.issue(repo.id, 3).await.unwrap().unwrap();
    assert_eq!((issue.title.as_str(), issue.body.as_str(), issue.is_pull), ("Third", "Body of 3", false));
    assert_eq!(issue.original_author, Some(format!("{}/octo", there.url)));
    for (number, state) in [(1, "open"), (2, "merged"), (3, "open"), (4, "open"), (5, "open"), (6, "open")] {
        let issue = core.issue(repo.id, number).await.unwrap().unwrap();
        assert_eq!((issue.state.as_str(), issue.is_pull), (state, [2, 4, 5].contains(&number)), "{number}");
    }
    // It has what the fork had, not what the branch of that name has here.
    let issue = core.issue(repo.id, 5).await.unwrap().unwrap();
    let pull = core.pull(issue.id).await.unwrap().unwrap();
    assert_eq!((pull.head_repo_id, pull.head_label(&issue).as_str()), (None, "unknown:main"));
    assert_eq!(pull.head_commit.as_ref(), Some(&in_fork));
    let tips = core.pull_tips(&issue, &pull).await.unwrap();
    assert_eq!((tips.head.unwrap().to_string(), tips.behind), (in_fork.clone(), None));
    // What a merged one changed can be seen.
    let issue = core.issue(repo.id, 2).await.unwrap().unwrap();
    let pull = core.pull(issue.id).await.unwrap().unwrap();
    assert_eq!((pull.base_commit, pull.head_commit), (Some(tip), Some(in_fork)));
    let issue = core.issue(repo.id, 4).await.unwrap().unwrap();
    assert_eq!(core.pull(issue.id).await.unwrap().unwrap().head_repo_id, Some(repo.id));
    // In the order in which they were written, wherever they came from.
    assert_eq!(comments(&core, repo.id, 1).await, ["Comment 10", "Comment 30", "Comment 40"]);
    assert_eq!(comments(&core, repo.id, 2).await, ["Review 15", "Comment 20", "Review 25"]);
    let releases = core.releases(repo.id, true, 0, 10).await.unwrap();
    assert_eq!(releases.iter().map(|r| r.tag.as_str()).collect::<Vec<_>>(), ["v2", "v1"]);
    let files = core.release_assets(releases[0].id).await.unwrap();
    assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["two.txt"]);
    assert_eq!(std::fs::read(core.release_asset_path(files[0].id)).unwrap(), b"second");
    assert_eq!(std::fs::read_dir(core.config.data_dir.join("releases")).unwrap().count(), 1);
    assert!(std::fs::read_dir(core.lfs_tmp_dir()).unwrap().next().is_none(), "nothing is left lying around");
    // No page was asked for in vain, but where nothing says whether there
    // is another.
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    let pages = |name: &str| asked.iter().filter(|a| a.split('?').next() == Some(name)).count();
    assert_eq!(["labels", "milestones", "pulls", "issues", "issues/comments", "releases"].map(pages), [3, 1, 2, 2, 4, 1]);
    assert!(asked.contains(&"issues?state=all&type=issues&limit=50&page=2".to_owned()), "{asked:?}");
}

/// Like GitHub: its long lists have links that go on after an item, and
/// there are only so many requests.
fn github(web: &str, asked: &Asked, requests: usize) -> Router {
    let (lists, asked, web) = (lists(web), asked.clone(), web.to_owned());
    let list = async move |uri: Uri, headers: HeaderMap| -> Response {
        assert_eq!(headers["authorization"], "Bearer t0ken");
        assert_eq!(headers.get_all("accept").iter().count(), 1);
        let asked_for = uri.path_and_query().unwrap().to_string();
        let count = {
            let mut asked = asked.lock().unwrap();
            asked.push(asked_for.clone());
            asked.len()
        };
        if count > requests {
            return (StatusCode::FORBIDDEN, [("x-ratelimit-remaining", "0")]).into_response();
        }
        let link = |after: usize| [("link", format!(r#"<{web}/repositories/1/issues?after={after}&page=2>; rel="next", <{web}/y>; rel="last""#))];
        let issues = |from: usize| {
            // The pull requests are among them.
            let mut all: Vec<Value> = lists["issues"].clone();
            all.extend(lists["pulls"].iter().map(|p| {
                let mut p = p.clone();
                p["pull_request"] = json!({});
                p
            }));
            all.sort_by_key(|i| i["number"].as_u64());
            json!(all.iter().skip(from).take(3).collect::<Vec<_>>()).to_string()
        };
        match uri.path() {
            "/repos/octo/engine" => "{}".into_response(),
            "/repos/octo/engine/issues" if asked_for.contains("page=1") => (link(3), issues(0)).into_response(),
            // Those in the middle can only be read by the links.
            "/repos/octo/engine/issues" => StatusCode::UNPROCESSABLE_ENTITY.into_response(),
            "/repositories/1/issues" if asked_for.contains("after=3") => issues(3).into_response(),
            path => match lists.get(path.trim_start_matches("/repos/octo/engine/")) {
                Some(items) => json!(items).to_string().into_response(),
                None => "[]".into_response(),
            },
        }
    };
    Router::new().route("/repos/{*rest}", get(list.clone())).route("/repositories/{*rest}", get(list))
}

/// Another keel has no list of all comments, but one for each issue.
#[tokio::test]
async fn comments_by_issue() {
    let asked = Asked::default();
    let there = Elsewhere::start(|_| {
        let asked = asked.clone();
        let issue = |number: u32, comments: Value| json!({ "number": number, "title": "x", "state": "open", "comments": comments });
        let list = async move |Path(name): Path<String>, Query(q): Query<HashMap<String, String>>| -> Response {
            asked.lock().unwrap().push(name.clone());
            let items = match name.as_str() {
                _ if q["page"] != "1" => json!([]),
                "issues/comments" => return StatusCode::BAD_REQUEST.into_response(),
                "issues" => json!([issue(1, json!(2)), issue(2, json!(0)), issue(3, json!(null))]),
                "issues/1/comments" => json!([{ "body": "One", "created_at": minute(1) }, { "body": "Two", "created_at": minute(3) }]),
                "issues/3/comments" => json!([{ "body": "Three", "created_at": minute(2) }]),
                "pulls" => json!([issue(4, json!(1))]),
                "pulls/4/comments" => json!([
                    { "body": "Four", "path": "a.txt", "line": 1, "diff_hunk": "@@ -0,0 +1 @@\n+a", "created_at": minute(4) }
                ]),
                _ => json!([]),
            };
            items.to_string().into_response()
        };
        Router::new().route("/api/v1/repos/octo/engine", get(async || "{}")).route("/api/v1/repos/octo/engine/{*list}", get(list))
    })
    .await;
    there.publish(&[("a.txt", "a")]);
    let (core, _, bob) = keel(there.root.path(), None).await;
    let client = crate::client(&core.config.outbound());
    let importing = importing(&core, &client, &bob, &there, Clock::start()).await;
    let repo = importing.repo.clone();
    assert_eq!(importing.run().await, None);
    assert_eq!(comments(&core, repo.id, 1).await, ["One", "Two"]);
    assert_eq!(comments(&core, repo.id, 3).await, ["Three"]);
    assert_eq!(comments(&core, repo.id, 4).await, ["**`a.txt`** line 1:\n\n```diff\n@@ -0,0 +1 @@\n+a\n```\n\nFour"]);
    let asked = asked.lock().unwrap();
    assert!(!asked.contains(&"issues/2/comments".to_owned()), "it has none");
    assert!(!asked.contains(&"pulls/1/comments".to_owned()), "an issue has no lines");
}

#[tokio::test]
async fn until_github_has_enough() {
    let asked = Asked::default();
    let there = Elsewhere::start(|url| github(url, &asked, 11)).await;
    there.publish(&[("a.txt", "a")]);
    let (core, _, bob) = keel(there.root.path(), None).await;
    let client = crate::client(&core.config.outbound());
    let mut importing = importing(&core, &client, &bob, &there, Clock::start()).await;
    importing.api.service = ImportService::GitHub;
    importing.api.base = format!("{}/repos/octo/engine", there.url);
    let repo = importing.repo.clone();
    assert_eq!(
        importing.run().await.unwrap(),
        "GitHub's rate limit was reached; try again later. What had arrived by then was kept."
    );
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    assert_eq!(asked, [
        "/repos/octo/engine",
        "/repos/octo/engine/labels?per_page=100&page=1",
        "/repos/octo/engine/milestones?state=all&per_page=100&page=1",
        "/repos/octo/engine/pulls?state=all&sort=created&direction=asc&per_page=100&page=1",
        "/repos/octo/engine/issues?state=all&sort=created&direction=asc&per_page=100&page=1",
        "/repositories/1/issues?after=3&page=2",
        "/repos/octo/engine/issues/comments?per_page=100&page=1",
        "/repos/octo/engine/pulls/comments?per_page=100&page=1",
        "/repos/octo/engine/releases?per_page=100&page=1",
        "/repos/octo/engine/pulls/2/reviews?per_page=100&page=1",
        "/repos/octo/engine/pulls/4/reviews?per_page=100&page=1",
        "/repos/octo/engine/pulls/5/reviews?per_page=100&page=1",
    ]);
    for number in 1..=6 {
        assert!(core.issue(repo.id, number).await.unwrap().is_some(), "{number}");
    }
    assert_eq!(comments(&core, repo.id, 2).await, ["Review 15", "Comment 20", "Review 25"]);
    let releases = core.releases(repo.id, true, 0, 10).await.unwrap();
    assert_eq!(releases.len(), 2);
    assert!(core.release_assets(releases[0].id).await.unwrap().is_empty(), "files aren't asked for any more");
}

#[tokio::test]
async fn imports_that_end_early() {
    let asked = Asked::default();
    let there = Elsewhere::start(|url| gitea(url, &asked)).await;
    let tip = there.publish(&[("a.txt", "a")]);
    let (core, ada, bob) = keel(there.root.path(), None).await;
    let client = crate::client(&core.config.outbound());

    // Once the time is up.
    let mut first = importing(&core, &client, &ada, &there, Clock::of(Duration::ZERO)).await;
    let repo = first.repo.id;
    // Names of files that come from there are in what it's doing.
    assert!(first.progress("é".repeat(1_000)).await.is_ok());
    assert_eq!(core.import(repo).await.unwrap().unwrap().progress, format!("{}…", "é".repeat(200)));
    assert_eq!(
        first.run().await.unwrap(),
        "The import took too long, so it was stopped at “Fetching the wiki”. What had arrived by then was kept."
    );
    assert_eq!(core.ref_snapshot(repo).await.unwrap()["refs/heads/main"].to_string(), tip);
    assert!(asked.lock().unwrap().is_empty());

    // Once the repository is deleted.
    let second = importing(&core, &client, &bob, &there, Clock::start()).await;
    core.delete_repo(&second.repo).await.unwrap();
    assert_eq!(second.run().await.unwrap(), DELETED);

    // If the source is something else.
    let unknown = Elsewhere::start(|_| Router::new()).await;
    unknown.publish(&[("a.txt", "a")]);
    let third = importing(&core, &client, &bob, &unknown, Clock::start()).await;
    assert_eq!(
        third.run().await.unwrap(),
        "Gitea doesn't know the repository; if it's private, give an access token that can read it. What had arrived by then was kept."
    );
}

/// What a merged pull request branched off from can be known to the source
/// only. It's looked into once everything else is done, if there's time and
/// room.
#[tokio::test]
async fn beginnings() {
    let commits = Arc::new(Mutex::new(Vec::<String>::new()));
    let there = Elsewhere::start(|_| {
        let commits = commits.clone();
        let list = async move |Path(name): Path<String>, Query(q): Query<HashMap<String, String>>| {
            let commits = commits.lock().unwrap();
            let pull = |number: u32, merge_base: &str| {
                json!({ "number": number, "title": "x", "state": "closed", "merged_at": AT, "merge_commit_sha": commits[1],
                    "merge_base": merge_base, "base": { "ref": "main", "sha": commits[1] } })
            };
            match name.as_str() {
                "pulls" if q["page"] == "1" => json!([pull(1, &commits[0]), pull(2, "?")]).to_string(),
                _ => "[]".into(),
            }
        };
        Router::new().route("/api/v1/repos/octo/engine", get(async || "{}")).route("/api/v1/repos/octo/engine/{*list}", get(list))
    })
    .await;
    // The branch was moved forward to them.
    let made = [there.publish(&[("a.txt", "a")]), there.publish(&[("a.txt", "b")])];
    there.git(&["push", "-q", "../octo/engine.git", "HEAD:refs/pull/1/head", "HEAD:refs/pull/2/head"]);
    commits.lock().unwrap().extend(made.clone());
    let (core, ada, bob) = keel(there.root.path(), None).await;
    let client = crate::client(&core.config.outbound());
    let found = async |repo: i64| {
        let mut found = Vec::new();
        for number in [1, 2] {
            let issue = core.issue(repo, number).await.unwrap().unwrap();
            found.push(core.pull(issue.id).await.unwrap().unwrap().base_commit);
        }
        found
    };
    let first = importing(&core, &client, &ada, &there, Clock::start()).await;
    let repo = first.repo.id;
    assert_eq!(first.run().await, None);
    assert_eq!(found(repo).await, [Some(made[0].clone()), Some(String::new())]);

    let mut second = importing(&core, &client, &bob, &there, Clock::start()).await;
    assert!(second.git().await.is_ok() && second.issues().await.is_ok());
    second.clock = Clock::of(Duration::ZERO);
    assert!(second.find_beginnings(false).await.is_ok(), "nothing went wrong");
    assert_eq!(found(second.repo.id).await, [None, None]);
    // What the source said is still known then.
    (second.clock, second.kept) = (Clock::start(), MAX_TEXTS);
    assert!(second.find_beginnings(false).await.is_ok());
    assert_eq!((found(second.repo.id).await, second.kept), (vec![Some(made[0].clone()), None], MAX_TEXTS + 40));
}

#[tokio::test]
async fn more_texts_than_fit() {
    let long = "x".repeat(300_000);
    let there = Elsewhere::start(|_| {
        let issues = async move |Query(q): Query<HashMap<String, String>>| {
            let page: i64 = q["page"].parse().unwrap();
            json!([{ "number": page, "title": "Long", "body": long, "state": "open" }]).to_string()
        };
        Router::new()
            .route("/api/v1/repos/octo/engine", get(async || "{}"))
            .route("/api/v1/repos/octo/engine/issues", get(issues))
            .route("/api/v1/repos/octo/engine/releases", get(async || r#"{ "message": "Not a list" }"#))
            .route("/api/v1/repos/octo/engine/labels", get(async || "<html>"))
    })
    .await;
    there.publish(&[("a.txt", "a")]);
    let (core, ada, _) = keel(there.root.path(), None).await;
    let client = crate::client(&core.config.outbound());
    let importing = importing(&core, &client, &ada, &there, Clock::start()).await;
    let repo = importing.repo.id;
    assert_eq!(
        importing.run().await.unwrap(),
        "Gitea has more than 1 MiB of texts, more than keel imports. What had arrived by then was kept. \
         Gitea sent something unexpected for /labels: expected value at line 1 column 1."
    );
    assert!(core.issue(repo, 3).await.unwrap().is_some());
    assert!(core.issue(repo, 4).await.unwrap().is_none());
}

#[tokio::test]
async fn put_aside() {
    let dir = tempfile::tempdir().unwrap();
    let (core, ..) = keel(dir.path(), None).await;
    let mut aside = Aside::<String>::new(&core).await.unwrap();
    assert!(std::fs::read_dir(core.lfs_tmp_dir()).unwrap().next().is_none(), "nothing has to be cleaned up");
    let things: Vec<(i64, String)> = (0..250).map(|n| (n * 7 % 250, format!("{n}\n\u{0}{}", "ä".repeat(n as usize)))).collect();
    for part in things.chunks(60) {
        aside.put(part.to_vec()).await.unwrap();
    }
    aside.put(vec![(-1, "x".repeat(5 << 20)), (3, "after the other 3".into())]).await.unwrap();
    let mut aside = aside.in_order().await.unwrap();
    let mut parts = Vec::new();
    loop {
        let part = aside.take().await.unwrap();
        if part.is_empty() {
            break;
        }
        parts.push(part);
    }
    // Neither too many at once, nor too much.
    assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), [1, 100, 100, 51]);
    let mut expected = things;
    expected.sort_by_key(|(key, _)| *key);
    expected.insert(4, (3, "after the other 3".into()));
    assert!(parts.concat()[1..].iter().eq(expected.iter().map(|(_, thing)| thing)));
}
