//! What a file's page and its blame share, as on GitHub: the file tree on
//! the left, and the bar above the code (Preview, Code or Blame; raw, copy,
//! download, edit and delete).

use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::Response;
use keel_git::{EntryKind, GitRepo, Oid, TreeEntry};

use crate::extract::Path;
use crate::render::{escape, file_name};
use crate::repo::{encode_path, join, load, with_git};
use crate::session::Viewer;
use crate::{AppError, AppResult, AppState};

/// Entries of all folders that are open when the page is loaded, and of one
/// that's opened; bigger folders link to their page for the rest.
const MAX_ENTRIES: usize = 1000;
/// No more of them once their links take this much: each has the whole path.
const MAX_LINKS: usize = 1 << 20;

/// One of the views of a file: Preview (rendered Markdown), Code or Blame.
pub(crate) struct Mode {
    pub label: &'static str,
    pub url: String,
    pub active: bool,
}

/// The bar above a file's content.
pub(crate) struct FileBar {
    pub modes: Vec<Mode>,
    /// "12 lines · 1.2 KiB".
    pub meta: String,
    pub raw_url: String,
    pub download_url: String,
    /// Copying needs the text: not for binary, LFS or very large files.
    pub copyable: bool,
    pub edit_url: Option<String>,
    pub delete_url: Option<String>,
    /// Who locked the file with Git LFS.
    pub locked_by: Option<String>,
    /// Blame: the scale from older to newer changes.
    pub age_scale: bool,
}

impl FileBar {
    /// The bar for `path` at `rev` (URL-encoded) in the repository at
    /// `base`, showing `active` (`preview`, `code` or `blame`).
    pub(crate) fn new(base: &str, rev_url: &str, path: &str, active: &str, markdown: bool, blamable: bool) -> Self {
        let path_url = encode_path(path);
        let blob = format!("{base}/blob/{rev_url}/{path_url}");
        let mut modes = Vec::new();
        if markdown {
            modes.push(Mode { label: "Preview", url: blob.clone(), active: active == "preview" });
            modes.push(Mode { label: "Code", url: format!("{blob}?plain=1"), active: active == "code" });
        } else {
            modes.push(Mode { label: "Code", url: blob, active: active == "code" });
        }
        if blamable {
            modes.push(Mode { label: "Blame", url: format!("{base}/blame/{rev_url}/{path_url}"), active: active == "blame" });
        }
        let raw_url = format!("{base}/raw/{rev_url}/{path_url}");
        Self {
            modes,
            meta: String::new(),
            download_url: format!("{raw_url}?download=1"),
            raw_url,
            copyable: blamable,
            edit_url: None,
            delete_url: None,
            locked_by: None,
            age_scale: false,
        }
    }
}

/// The file tree beside the file or folder at `path` (HTML; a folder's ends
/// with a slash): the top of the tree, with the folders leading to `path`
/// open and the others loaded when opened (`tree_list`).
pub(crate) fn tree_html(g: &GitRepo, base: &str, rev: &str, commit: Oid, path: &str) -> keel_git::Result<String> {
    let mut levels = Vec::new();
    let mut start = 0;
    loop {
        let (dir, rest) = (path[..start].trim_end_matches('/'), &path[start..]);
        let Some((entries, total)) = g.list(commit, dir, 0, MAX_ENTRIES)? else { break };
        let (way, end) = rest.split_once('/').map_or((rest, None), |(name, _)| (name, Some(start + name.len() + 1)));
        levels.push(Level { dir, way, entries, total });
        match end {
            Some(end) => start = end,
            None => break,
        }
    }
    // Small folders leave their part to the larger ones.
    let mut by_size: Vec<usize> = (0..levels.len()).collect();
    by_size.sort_by_key(|&i| levels[i].total);
    let mut left = MAX_ENTRIES;
    for (done, i) in by_size.into_iter().enumerate() {
        let part = left / (levels.len() - done);
        left -= part.min(levels[i].total);
        levels[i].entries.truncate(part);
    }
    let mut tree = Tree { g, base, rev_url: encode_path(rev), commit, path, out: String::new() };
    tree.folder(&levels)?;
    Ok(tree.out)
}

/// A folder on the way to what the page shows.
struct Level<'a> {
    dir: &'a str,
    /// The next one, or the file; empty at the end of the way.
    way: &'a str,
    /// The first of its entries, and how many there are.
    entries: Vec<TreeEntry>,
    total: usize,
}

struct Tree<'a> {
    g: &'a GitRepo,
    base: &'a str,
    rev_url: String,
    commit: Oid,
    path: &'a str,
    out: String,
}

impl Tree<'_> {
    /// Writes the first of `levels`, and in it the others.
    fn folder(&mut self, levels: &[Level<'_>]) -> keel_git::Result<()> {
        let Some((level, rest)) = levels.split_first() else { return Ok(()) };
        self.out.push_str(r#"<ul class="tree-list">"#);
        // What leads to the page is there even if it isn't among the first.
        let found = match level.way {
            way if way.is_empty() || level.entries.iter().any(|e| e.name == way) => Vec::new(),
            way => self.g.find_entries(self.commit, level.dir, 1, |name, _| name == way)?,
        };
        let mut shown = 0;
        for e in level.entries.iter().chain(&found) {
            let on_way = e.name == level.way;
            if self.out.len() > MAX_LINKS && !on_way {
                continue;
            }
            shown += 1;
            let full = join(level.dir, &e.name);
            if e.kind == EntryKind::Dir && on_way && !rest.is_empty() {
                self.out.push_str(&format!(r#"<li><details open><summary class="tree-dir">{}</summary>"#, escape(&file_name(&e.name))));
                self.folder(rest)?;
                self.out.push_str("</details></li>");
            } else {
                self.entry(e, &encode_path(&full), full == self.path);
            }
        }
        if shown < level.total {
            let url = format!("{}/tree/{}/{}", self.base, self.rev_url, encode_path(level.dir));
            self.out.push_str(&format!(
                r#"<li><a class="tree-more" href="{}">{} more…</a></li>"#,
                url.trim_end_matches('/'),
                level.total - shown
            ));
        }
        self.out.push_str("</ul>");
        Ok(())
    }

    /// Writes a file, or a folder that's closed.
    fn entry(&mut self, e: &TreeEntry, path_url: &str, current: bool) {
        let (base, rev_url, name) = (self.base, &self.rev_url, escape(&file_name(&e.name)));
        self.out.push_str(&match e.kind {
            EntryKind::Dir => format!(
                r#"<li><details data-src="{base}/tree-list/{rev_url}/{path_url}"><summary class="tree-dir">{name}</summary><ul class="tree-list"><li><a class="tree-more" href="{base}/tree/{rev_url}/{path_url}">Open folder</a></li></ul></details></li>"#
            ),
            EntryKind::Submodule => format!(r#"<li><span class="tree-file">{name}</span></li>"#),
            _ => {
                let aria = if current { r#" aria-current="page""# } else { "" };
                format!(r#"<li><a class="tree-file" href="{base}/blob/{rev_url}/{path_url}"{aria}>{name}</a></li>"#)
            }
        });
    }
}

#[derive(serde::Serialize)]
struct ListedEntry {
    name: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dir: bool,
    /// Its page; submodules have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    /// Where a folder's entries are, in this form.
    #[serde(skip_serializing_if = "Option::is_none")]
    src: Option<String>,
}

#[derive(serde::Serialize)]
struct Listed {
    entries: Vec<ListedEntry>,
    /// How many there are besides these.
    more: usize,
}

/// `GET /{owner}/{repo}/tree-list/{rev}/{path}`: a folder's entries, for
/// opening it in the file tree.
pub async fn tree_list(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, rest)): Path<(String, String, String)>,
) -> AppResult<Response> {
    let (repo, _) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let base = format!("/{}/{}", repo.owner, repo.name);
    let listed = with_git(&state, &repo, move |g| {
        let r = g.resolve_rev_path(&rest).ok_or(AppError::NotFound)?;
        let (entries, total) = g.list(r.commit, &r.path, 0, MAX_ENTRIES)?.ok_or(AppError::NotFound)?;
        let rev_url = encode_path(&r.rev);
        let (mut list, mut size) = (Vec::new(), 0);
        for e in entries {
            let path_url = encode_path(&join(&r.path, &e.name));
            let url = |mode: &str| format!("{base}/{mode}/{rev_url}/{path_url}");
            size += e.name.len() + path_url.len();
            if size > MAX_LINKS {
                break;
            }
            let dir = e.kind == EntryKind::Dir;
            list.push(ListedEntry {
                dir,
                url: (e.kind != EntryKind::Submodule).then(|| url(if dir { "tree" } else { "blob" })),
                src: dir.then(|| url("tree-list")),
                name: file_name(&e.name).into_owned(),
            });
        }
        Ok(Listed { more: total - list.len(), entries: list })
    })
    .await?;
    let mut res = crate::send::json(&listed)?;
    let cache = if repo.is_private { "private, no-cache" } else { "public, no-cache" };
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        let bar = FileBar::new("/a/r", "main", "docs/READ ME.md", "code", true, true);
        let labels: Vec<(&str, bool)> = bar.modes.iter().map(|m| (m.label, m.active)).collect();
        assert_eq!(labels, [("Preview", false), ("Code", true), ("Blame", false)]);
        assert_eq!(bar.modes[1].url, "/a/r/blob/main/docs/READ%20ME.md?plain=1");
        assert_eq!(bar.download_url, "/a/r/raw/main/docs/READ%20ME.md?download=1");
        let bin = FileBar::new("/a/r", "main", "logo.png", "code", false, false);
        assert_eq!(bin.modes.len(), 1);
        assert!(!bin.copyable);
    }

    /// The file tree beside `path` in a repository with these empty files.
    fn tree_of(name: &str, files: &[String], path: &str) -> String {
        let dir = crate::tests::Scratch::new(name);
        keel_git::create_bare(&dir.0, "main").unwrap();
        let g = GitRepo::open(&dir.0).unwrap();
        let changes: Vec<_> = files.iter().map(|path| (path.as_str(), Some(&b""[..]))).collect();
        let who = keel_git::Identity::new("Ada", "ada@example.com");
        let commit = g.commit_files("main", None, &changes, "files", &who).unwrap();
        tree_html(&g, "/a/r", "main", commit, path).unwrap()
    }

    #[test]
    fn file_tree() {
        let files = ["a", "b & c/d", "b & c/e/f", "z/y"].map(str::to_owned);
        let tree = tree_of("tree-file", &files, "b & c/d");
        let open = r#"<li><details open><summary class="tree-dir">b &amp; c</summary><ul class="tree-list">"#;
        let closed = r#"<li><details data-src="/a/r/tree-list/main/b%20%26%20c/e"><summary class="tree-dir">e</summary>"#;
        let current = r#"<li><a class="tree-file" href="/a/r/blob/main/b%20%26%20c/d" aria-current="page">d</a></li>"#;
        for part in [open, closed, current] {
            assert!(tree.contains(part), "{part} in {tree}");
        }
        assert_eq!((tree.matches("<details").count(), tree.matches("aria-current").count(), tree.contains("more…")), (3, 1, false));
        assert_eq!(tree.matches("<ul").count(), tree.matches("</ul>").count());
        // Beside a folder's page, the folder is open.
        let folder = tree_of("tree-folder", &files, "b & c/");
        assert!(folder.contains(open) && folder.contains(closed), "{folder}");
        assert_eq!(folder, tree.replace(r#" aria-current="page""#, ""));
        // Nothing is where there's nothing.
        assert!(!tree_of("tree-none", &files, "none/x").contains("open"));
    }

    #[test]
    fn large_file_trees() {
        // Small folders are shown whole, and as much of a large one as
        // there's room for, with the way through it.
        let mut files: Vec<String> = (0..10).map(|i| format!("{i}")).collect();
        files.extend((0..1500).map(|i| format!("many/{i:04}")));
        files.extend((0..5).map(|i| format!("many/way/{i}")));
        for (path, shown, more) in [("many/way/3", 10 + 983 + 5, 517), ("many/1499", 10 + 988 + 1, 511)] {
            let tree = tree_of("tree-many", &files, path);
            assert_eq!(tree.matches(r#"class="tree-file""#).count(), shown, "{path}");
            let more = format!(r#"<li><a class="tree-more" href="/a/r/tree/main/many">{more} more…</a></li>"#);
            assert!(tree.contains(&more), "{more} in {tree}");
            assert!(tree.contains(&format!(r#"href="/a/r/blob/main/{path}" aria-current="page">"#)), "{tree}");
        }

        // Long paths take the room of many.
        let deep = vec!["d".repeat(200); 15].join("/");
        let mut files: Vec<String> = (0..1000).map(|i| format!("{deep}/{i:03}")).collect();
        files.push(format!("{deep}/last"));
        let path = files.last().unwrap();
        let tree = tree_of("tree-long", &files, path);
        assert!((MAX_LINKS..MAX_LINKS + 10_000).contains(&tree.len()), "{}", tree.len());
        assert!(tree.contains(r#" aria-current="page">last</a>"#) && tree.contains("more…"));
    }

    #[tokio::test]
    async fn opened_folders() {
        let deep = vec!["d".repeat(200); 15].join("/");
        let names: Vec<String> = (0..1200).map(|i| format!("many/{i:04}")).chain((0..500).map(|i| format!("{deep}/{i:03}"))).collect();
        let mut files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "")).collect();
        files.push(("many/sub/x", ""));
        let (state, _repo, _dir) = crate::tests::scratch_state("tree-list", &files).await;
        let list = async |path: String| {
            let list = tree_list(State(state.clone()), Viewer(None), Path(("ada".into(), "x".into(), format!("main/{path}")))).await;
            let text = crate::tests::text(list).await;
            (serde_json::from_str::<serde_json::Value>(&text).unwrap(), text.len())
        };
        let (many, _) = list("many".into()).await;
        assert_eq!(many["entries"].as_array().unwrap().len(), MAX_ENTRIES);
        let file = serde_json::json!({"name": "0000", "url": "/ada/x/blob/main/many/0000"});
        assert_eq!((&many["entries"][0]["name"], &many["entries"][1], &many["more"]), (&"sub".into(), &file, &201.into()));
        let (long, size) = list(deep).await;
        let shown = long["entries"].as_array().unwrap().len();
        assert!(shown > 300 && size < 2 * MAX_LINKS, "{shown} in {size}");
        assert_eq!(long["more"], 500 - shown);
        let (top, _) = list(String::new()).await;
        let folder = serde_json::json!({"name": "many", "dir": true, "url": "/ada/x/tree/main/many", "src": "/ada/x/tree-list/main/many"});
        assert_eq!(top["entries"][1], folder);
    }
}
