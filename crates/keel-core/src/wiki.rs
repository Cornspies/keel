//! Wikis. Like GitHub's, a repository's wiki is a second git repository
//! (`<id>.wiki.git` on disk, cloned as `<repo>.wiki.git`) holding one
//! Markdown file per page: `Getting-Started.md` is the page "Getting
//! Started". People edit pages on the web or clone the wiki and push.
//!
//! Pages can be in subdirectories (they're found by name), `Home` is the
//! front page, and `_Sidebar` and `_Footer` are shown around every page.
//! Anyone who can read the repository can read its wiki; people with write
//! access can change it.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use keel_git::{CommitSummary, EntryKind, GitRepo, Identity, Oid, RefChange};
use serde_json::{Value, json};

use crate::events::EventTarget;
use crate::file_edits::editable_text;
use crate::pushes::{Pusher, Receiving};
use crate::{Core, Error, Repo, Reservation, Result, User, conflict, invalid};

/// Branch for new wikis (pushes may use another, e.g. GitHub's `master`).
const WIKI_BRANCH: &str = "main";
const MAX_TITLE: usize = 100;
/// The largest file shown as a page.
const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
/// How many files and folders are looked at for pages, those at the top
/// level first. (Every page shows a list of all of them.)
const MAX_FILES: usize = 20_000;
/// How many changed pages the activity feed and webhooks are told about.
const FEED_PAGES: usize = 3;
const HOOK_PAGES: usize = 300;
/// Extensions of page files, the first for new pages.
const EXTENSIONS: [&str; 2] = [".md", ".markdown"];
/// Pages shown around every page.
pub const SPECIAL: [&str; 2] = ["_Sidebar", "_Footer"];
/// Commits of a web edit are retried this often when someone pushed to
/// the wiki at the same moment.
const ATTEMPTS: usize = 3;

/// A page: its name (the file name without extension, e.g.
/// `Getting-Started`) and where it is in the wiki repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiPage {
    pub name: String,
    pub path: String,
}

impl WikiPage {
    /// "Getting Started".
    pub fn title(&self) -> String {
        page_title(&self.name)
    }

    /// `_Sidebar` and `_Footer`, which aren't listed.
    pub fn is_special(&self) -> bool {
        self.name.starts_with('_')
    }
}

/// The title of the page `name`: hyphens are spaces, except where titles
/// had some themselves. `Notes---2025` was "Notes - 2025", and what
/// `A--B` was can't be told, so it stays as it is.
pub fn page_title(name: &str) -> String {
    let mut title = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(at) = rest.find('-') {
        title.push_str(&rest[..at]);
        let after = rest[at..].trim_start_matches('-');
        let hyphens = rest.len() - at - after.len();
        let between = !title.is_empty() && !after.is_empty();
        match hyphens {
            1 if between => title.push(' '),
            3.. if between => {
                title.push(' ');
                title.push_str(&"-".repeat(hyphens - 2));
                title.push(' ');
            }
            n => title.push_str(&"-".repeat(n)),
        }
        rest = after;
    }
    title.push_str(rest);
    title
}

/// The page name for a title: "Getting Started" is `Getting-Started`, and
/// so is "Getting Started.md".
pub fn page_name(title: &str) -> Result<String> {
    let title = without_extension(title.trim());
    let name: String = title.split_whitespace().collect::<Vec<_>>().join("-");
    if name.is_empty() {
        return invalid("Pages need a title.");
    }
    if name.chars().count() > MAX_TITLE {
        return invalid(format!("Page titles are at most {MAX_TITLE} characters."));
    }
    if name.starts_with('.') || name.chars().any(|c| c.is_control() || "/\\:*?\"<>|[]#%".contains(c)) {
        return invalid("Page titles can't start with “.” or contain / \\ : * ? \" < > | [ ] # %.");
    }
    // `_pages`, `_new`, … are the wiki's own addresses.
    if name.starts_with('_') && !SPECIAL.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
        return invalid("Only _Sidebar and _Footer can start with “_”.");
    }
    Ok(name)
}

fn without_extension(name: &str) -> &str {
    EXTENSIONS.iter().find_map(|ext| name.strip_suffix(ext)).unwrap_or(name)
}

/// The page name of a file, if it's a page.
fn name_of(path: &str) -> Option<&str> {
    let file = path.rsplit('/').next()?;
    EXTENSIONS.iter().find_map(|ext| file.strip_suffix(ext)).filter(|n| !n.is_empty())
}

/// All pages in the wiki at `commit`, by title (`Home` first).
fn pages_at(g: &GitRepo, commit: Oid) -> keel_git::Result<Vec<WikiPage>> {
    let (files, _all) = g.files(commit, MAX_FILES)?;
    let mut pages: Vec<WikiPage> = files
        .into_iter()
        .filter_map(|f| Some(WikiPage { name: name_of(&f.path)?.to_owned(), path: f.path }))
        .collect();
    // Names ignore case; at the top level wins, then the shorter path.
    pages.sort_by_cached_key(|p| (p.name.to_lowercase(), p.path.matches('/').count(), p.path.clone()));
    pages.dedup_by(|b, a| a.name.eq_ignore_ascii_case(&b.name));
    pages.sort_by_cached_key(|p| (!p.name.eq_ignore_ascii_case("home"), p.name.to_lowercase()));
    Ok(pages)
}

/// The page `name`, ignoring case.
fn page_named<'a>(pages: &'a [WikiPage], name: &str) -> Option<&'a WikiPage> {
    pages.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

/// The page an address or a link means. Files can have any name, so the one
/// with just this name comes first; then without the extension, by title,
/// and with other spaces or hyphens (there are two) between the words.
fn find_page<'a>(pages: &'a [WikiPage], name: &str) -> Option<&'a WikiPage> {
    let bare = without_extension(name);
    let words = |name: &str| {
        let words = name.split(|c: char| matches!(c, '-' | '\u{2010}') || c.is_whitespace()).filter(|w| !w.is_empty());
        words.collect::<Vec<_>>().join("-").to_lowercase()
    };
    page_named(pages, name)
        .or_else(|| page_named(pages, bare))
        .or_else(|| {
            let title = title_key(bare);
            pages.iter().find(|p| title_key(&p.name) == title)
        })
        .or_else(|| {
            let wanted = words(bare);
            pages.iter().find(|p| !wanted.is_empty() && words(&p.name) == wanted)
        })
}

/// The same for all names whose titles look the same, but for the case.
fn title_key(name: &str) -> String {
    as_shown(&page_title(name)).to_lowercase()
}

/// A title the way pages show it and forms send it back: without line
/// breaks, and with single spaces.
fn as_shown(title: &str) -> String {
    title.replace(['\r', '\n'], "").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of `page` at `commit` and whether its lines end with `\r\n`; or
/// why it can't be changed in the browser, as part of a sentence.
fn text_of(g: &GitRepo, commit: Oid, page: &WikiPage, blob: &keel_git::Blob) -> keel_git::Result<std::result::Result<(String, bool), &'static str>> {
    // What's written there would be another file (see [`crate::check_path`]).
    if page.path.contains('\u{FFFD}') {
        return Ok(Err("its name isn't in UTF-8"));
    }
    if g.kind_at(commit, &page.path)? == Some(EntryKind::Symlink) {
        return Ok(Err("it's a symbolic link to another file"));
    }
    Ok(editable_text(&blob.data).map(|(text, crlf)| (text.to_owned(), crlf)))
}

/// A page's contents.
#[derive(Clone, Debug)]
pub struct WikiContent {
    pub page: WikiPage,
    pub text: String,
    /// Why it can't be changed in the browser, if it can't, as part of a
    /// sentence.
    pub fixed: Option<&'static str>,
    /// The commit it was read from (for edits: what they're based on).
    pub commit: Oid,
    /// The last change to the page, up to `commit`.
    pub last: Option<CommitSummary>,
}

/// What a change did to a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WikiAction {
    Created,
    Edited,
    Deleted,
}

impl WikiAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Edited => "edited",
            Self::Deleted => "deleted",
        }
    }
}

/// A page changed by an edit or a push, for the activity feed and webhooks.
#[derive(Clone, Debug)]
pub struct WikiChange {
    pub name: String,
    pub action: WikiAction,
    pub commit: Oid,
}

/// A page to save from the web.
pub struct WikiEdit<'a> {
    /// The page being edited; `None` to create one.
    pub page: Option<&'a str>,
    pub title: &'a str,
    pub text: &'a str,
    /// Commit message; a default one when empty.
    pub message: &'a str,
    /// The commit the editor started from, to detect conflicting edits.
    pub base: Option<Oid>,
}

/// What a git client asked for: a repository or its wiki.
#[derive(Clone, Debug)]
pub struct GitTarget {
    pub repo: Repo,
    pub wiki: bool,
}

/// How to run git for a [`GitTarget`].
pub struct GitSession {
    pub path: PathBuf,
    /// Environment for `receive-pack`: push limits and keel's hooks.
    pub env: Vec<(String, String)>,
    /// A push, for [`Core::after_receive`] once git has ended.
    pub push: Option<Receiving>,
}

impl Core {
    pub fn wiki_path(&self, repo_id: i64) -> PathBuf {
        self.config.repos_dir().join(format!("{repo_id}.wiki.git"))
    }

    /// Whether the wiki exists (it's created with the first page or push).
    pub fn has_wiki(&self, repo_id: i64) -> bool {
        self.wiki_path(repo_id).is_dir()
    }

    pub(crate) async fn ensure_wiki(&self, repo_id: i64) -> Result<()> {
        let path = self.wiki_path(repo_id);
        tokio::task::spawn_blocking(move || match keel_git::create_bare(&path, WIKI_BRANCH) {
            // Someone else just created it.
            Err(_) if path.join("HEAD").is_file() => Ok(()),
            r => r,
        })
        .await
        .map_err(anyhow::Error::from)??;
        Ok(())
    }

    async fn wiki_git<T: Send + 'static>(
        &self,
        repo_id: i64,
        f: impl FnOnce(&GitRepo) -> keel_git::Result<T> + Send + 'static,
    ) -> Result<T> {
        let path = self.wiki_path(repo_id);
        let result = tokio::task::spawn_blocking(move || f(&GitRepo::open(&path)?))
            .await
            .map_err(anyhow::Error::from)?;
        Ok(result?)
    }

    /// The wiki's pages, `Home` first, then by title; empty without a wiki.
    pub async fn wiki_pages(&self, repo_id: i64) -> Result<Vec<WikiPage>> {
        if !self.has_wiki(repo_id) {
            return Ok(Vec::new());
        }
        self.wiki_git(repo_id, |g| match wiki_tip(g)? {
            Some((_, tip)) => pages_at(g, tip),
            None => Ok(Vec::new()),
        })
        .await
    }

    /// The page that an address or a link means by `name`, now or at commit
    /// `rev`.
    pub async fn wiki_page(&self, repo_id: i64, name: &str, rev: Option<Oid>) -> Result<Option<WikiContent>> {
        if !self.has_wiki(repo_id) {
            return Ok(None);
        }
        let name = name.to_owned();
        self.wiki_git(repo_id, move |g| {
            let commit = match rev {
                Some(rev) => rev,
                None => match wiki_tip(g)? {
                    Some((_, tip)) => tip,
                    None => return Ok(None),
                },
            };
            let Some(page) = find_page(&pages_at(g, commit)?, &name).cloned() else { return Ok(None) };
            // A file too large to be a page (someone pushed it) isn't one.
            let Some(blob) = g.blob(commit, &page.path, MAX_PAGE_BYTES)? else { return Ok(None) };
            let last = g.log(commit, &page.path, 0, 1)?.into_iter().next();
            let (text, fixed) = match text_of(g, commit, &page, &blob)? {
                Ok((text, _)) => (text, None),
                Err(why) => (String::from_utf8_lossy(&blob.data).into_owned(), Some(why)),
            };
            Ok(Some(WikiContent { text, fixed, page, commit, last }))
        })
        .await
        .or_else(|e| match e {
            // An unknown revision.
            Error::Internal(_) if rev.is_some() => Ok(None),
            e => Err(e),
        })
    }

    /// A file of the wiki (e.g. an image a page shows): which blob of the
    /// repository at [`wiki_path`](Self::wiki_path) it is, and its size.
    pub async fn wiki_file(&self, repo_id: i64, path: &str) -> Result<Option<keel_git::BlobInfo>> {
        if !self.has_wiki(repo_id) {
            return Ok(None);
        }
        let path = path.to_owned();
        self.wiki_git(repo_id, move |g| match wiki_tip(g)? {
            Some((_, tip)) => g.blob_info(tip, &path),
            None => Ok(None),
        })
        .await
    }

    /// Changes to a page, newest first.
    pub async fn wiki_history(&self, repo_id: i64, name: &str, skip: usize, limit: usize) -> Result<Option<(WikiPage, Vec<CommitSummary>)>> {
        if !self.has_wiki(repo_id) {
            return Ok(None);
        }
        let name = name.to_owned();
        self.wiki_git(repo_id, move |g| {
            let Some((_, tip)) = wiki_tip(g)? else { return Ok(None) };
            let Some(page) = find_page(&pages_at(g, tip)?, &name).cloned() else { return Ok(None) };
            let log = g.log(tip, &page.path, skip, limit)?;
            Ok(Some((page, log)))
        })
        .await
    }

    /// Creates or changes a page as `user`. Returns its name, which stays
    /// the same if the title does: names that were pushed don't have to be
    /// ones that titles make.
    ///
    /// It's an [`Error::Conflict`] if someone else changed or deleted the
    /// page since `edit.base`.
    pub async fn save_wiki_page(&self, repo: &Repo, user: &User, edit: WikiEdit<'_>) -> Result<String> {
        crate::issues::ensure_unarchived(&self.db, repo.id).await?;
        let named = match page_name(edit.title) {
            Err(Error::Invalid(why)) if edit.page.is_some() => Err(why),
            name => Ok(name?),
        };
        let title = as_shown(edit.title);
        let text = edit.text.replace("\r\n", "\n");
        // Wikis count towards the owner's storage.
        let room = self.reserve_repo_storage(repo.id, edit.text.len() as u64 + 1).await?;
        self.ensure_wiki(repo.id).await?;
        let old = edit.page.map(str::to_owned);
        let (message, base) = (edit.message.trim().to_owned(), edit.base);
        let (who_name, who_email, signer) = (user.username.clone(), self.commit_email(user), self.signer());
        let saved = self
            .wiki_git(repo.id, move |g| {
                let who = Identity::new(&who_name, &who_email).signed_by(&*signer);
                for _ in 0..ATTEMPTS {
                    let (branch, tip) = match wiki_tip(g)? {
                        Some(t) => t,
                        None => (g.default_branch()?.unwrap_or_else(|| WIKI_BRANCH.into()), Oid::ZERO_SHA1),
                    };
                    let tip = Some(tip).filter(|t| !t.is_zero());
                    let pages = match tip {
                        Some(t) => pages_at(g, t)?,
                        None => Vec::new(),
                    };
                    let page = match &old {
                        None => None,
                        // This one, and no other with a similar name.
                        Some(old) => match page_named(&pages, old) {
                            None => return Ok(conflict("Someone deleted or renamed this page while you were editing it.")),
                            page => page,
                        },
                    };
                    let name = match (page, &named) {
                        (Some(page), _) if as_shown(&page.title()) == title => page.name.clone(),
                        (_, Ok(name)) => name.clone(),
                        (_, Err(why)) => return Ok(invalid(why)),
                    };
                    let taken = |path: &str| -> keel_git::Result<bool> {
                        let others = pages.iter().filter(|p| page.is_none_or(|page| page.path != p.path));
                        let title = title_key(&name);
                        if others.into_iter().any(|p| title_key(&p.name) == title) {
                            return Ok(true);
                        }
                        // (Very large wikis have files that aren't among them,
                        // and folders can be called `Home.md` too.)
                        Ok(tip.map_or(Ok(None), |tip| g.kind_at(tip, path))?.is_some())
                    };
                    let called = || format!("There already is a page called “{}”.", page_title(&name));
                    let mut crlf = false;
                    let (changes, default_message, action) = match (page, tip) {
                        (None, _) | (_, None) => {
                            let path = format!("{name}{}", EXTENSIONS[0]);
                            if taken(&path)? {
                                return Ok(invalid(called()));
                            }
                            (vec![(path, true)], format!("Create {}", page_title(&name)), WikiAction::Created)
                        }
                        (Some(page), Some(tip)) => {
                            // Changed since the editor opened? (Other pages may have.)
                            if let Some(base) = base
                                && base != tip
                            {
                                let before = g.blob_info(base, &page.path).ok().flatten().map(|b| b.id);
                                let now = g.blob_info(tip, &page.path)?.map(|b| b.id);
                                if before != now {
                                    return Ok(conflict("Someone else changed this page while you were editing it."));
                                }
                            }
                            let fixed = match g.blob(tip, &page.path, MAX_PAGE_BYTES)? {
                                Some(blob) => text_of(g, tip, page, &blob)?.map(|(_, ends)| crlf = ends).err(),
                                None => Some("it's too large"),
                            };
                            if let Some(why) = fixed {
                                return Ok(invalid(format!("This page can't be edited in the browser: {why}.")));
                            }
                            if page.name == name {
                                (vec![(page.path.clone(), true)], format!("Update {}", page.title()), WikiAction::Edited)
                            } else {
                                let dir = page.path.rfind('/').map_or("", |at| &page.path[..=at]);
                                let ext = EXTENSIONS.iter().find(|e| page.path.ends_with(*e)).unwrap_or(&EXTENSIONS[0]);
                                let path = format!("{dir}{name}{ext}");
                                if taken(&path)? {
                                    return Ok(invalid(called()));
                                }
                                let message = format!("Rename {} to {}", page.title(), page_title(&name));
                                (vec![(page.path.clone(), false), (path, true)], message, WikiAction::Edited)
                            }
                        }
                    };
                    let message = if message.is_empty() { default_message } else { message.clone() };
                    // Lines end as they did.
                    let text = if crlf { Cow::Owned(text.replace('\n', "\r\n")) } else { Cow::Borrowed(&text) };
                    let files: Vec<(&str, Option<&[u8]>)> =
                        changes.iter().map(|(p, write)| (p.as_str(), write.then_some(text.as_bytes()))).collect();
                    match g.commit_files(&branch, tip, &files, &message, &who) {
                        Ok(commit) => return Ok(Ok((commit, action, name))),
                        // A push or another edit moved the branch: try again.
                        Err(_) if wiki_tip(g)?.map(|(_, t)| t) != tip => continue,
                        Err(e) => return Err(e),
                    }
                }
                Ok(invalid("The wiki is changing too fast; try again."))
            })
            .await?;
        let (commit, action, name) = saved?;
        let change = WikiChange { name: name.clone(), action, commit };
        self.after_wiki_change(repo, Some(user.id), vec![change], Some(Arc::new(room))).await;
        Ok(name)
    }

    /// Deletes the page `name` (ignoring case).
    pub async fn delete_wiki_page(&self, repo: &Repo, user: &User, name: &str) -> Result<()> {
        if !self.has_wiki(repo.id) {
            return Err(Error::NotFound);
        }
        crate::issues::ensure_unarchived(&self.db, repo.id).await?;
        let name = name.to_owned();
        let (who_name, who_email, signer) = (user.username.clone(), self.commit_email(user), self.signer());
        let deleted = self
            .wiki_git(repo.id, move |g| {
                let who = Identity::new(&who_name, &who_email).signed_by(&*signer);
                for _ in 0..ATTEMPTS {
                    let Some((branch, tip)) = wiki_tip(g)? else { return Ok(None) };
                    let Some(page) = page_named(&pages_at(g, tip)?, &name).cloned() else { return Ok(None) };
                    if g.kind_at(tip, &page.path)?.is_none() {
                        return Ok(Some(invalid("The name of this page isn't in UTF-8, so deleting it takes git.")));
                    }
                    match g.commit_files(&branch, Some(tip), &[(&page.path, None)], &format!("Delete {}", page.title()), &who) {
                        Ok(commit) => return Ok(Some(Ok((page.name, commit)))),
                        Err(_) if wiki_tip(g)?.map(|(_, t)| t) != Some(tip) => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(keel_git::Error::Other("the wiki is changing too fast".into()))
            })
            .await?;
        let (name, commit) = deleted.ok_or(Error::NotFound)??;
        self.after_wiki_change(repo, Some(user.id), vec![WikiChange { name, action: WikiAction::Deleted, commit }], None).await;
        Ok(())
    }

    /// Maintenance, the activity feed and `gollum` webhooks after the wiki
    /// changed. `room` was held for what came with it, if something did.
    /// Failures are logged: the change itself happened.
    pub(crate) async fn after_wiki_change(
        &self,
        repo: &Repo,
        actor: Option<i64>,
        changes: Vec<WikiChange>,
        room: Option<Arc<Reservation>>,
    ) {
        let (path, core, repo_id) = (self.wiki_path(repo.id), self.clone(), repo.id);
        tokio::spawn(async move {
            core.maintain(repo_id, path.clone()).await;
            core.count_arrived(repo_id, room.as_deref()).await;
            core.repack(repo_id, path).await;
            core.remove_files_if_gone(repo_id).await;
        });
        if changes.is_empty() {
            return;
        }
        if let Err(e) = self.record_wiki(repo, actor, &changes).await {
            tracing::warn!("recording wiki changes failed: {e}");
        }
    }

    async fn record_wiki(&self, repo: &Repo, actor: Option<i64>, changes: &[WikiChange]) -> Result<()> {
        let pages: Vec<Value> = changes
            .iter()
            .filter(|c| !c.name.starts_with('_'))
            .map(|c| json!({ "name": c.name, "action": c.action.as_str() }))
            .collect();
        if actor.is_some() && !pages.is_empty() {
            let data = json!({ "count": pages.len(), "pages": pages.iter().take(FEED_PAGES).collect::<Vec<_>>() });
            self.add_event(repo.id, actor, "wiki", EventTarget::default(), data).await?;
        }
        // GitHub's `gollum` event, which knows created and edited pages.
        let url = format!("{}/{}/{}/wiki", self.config.base_url, repo.owner, repo.name);
        let pages: Vec<Value> = changes
            .iter()
            .filter(|c| c.action != WikiAction::Deleted)
            .take(HOOK_PAGES)
            .map(|c| {
                json!({
                    "page_name": c.name,
                    "title": page_title(&c.name),
                    "summary": null,
                    "action": c.action.as_str(),
                    "sha": c.commit.to_string(),
                    "html_url": format!("{url}/{}", form_urlencoded::byte_serialize(c.name.as_bytes()).collect::<String>().replace('+', "%20")),
                })
            })
            .collect();
        if pages.is_empty() {
            return Ok(());
        }
        let payload = json!({
            "pages": pages,
            "repository": self.repo_json(repo),
            "sender": self.sender_json(actor).await?,
        });
        self.enqueue_webhooks(repo.id, "gollum", "", &payload).await
    }

    // -- Git access ---------------------------------------------------------

    /// The repository or wiki a clone URL's `owner/name` refers to: `name`
    /// may end in `.git`, and in `.wiki` for the wiki. Follows renames.
    pub async fn git_target(&self, owner: &str, name: &str) -> Result<Option<GitTarget>> {
        let name = name.strip_suffix(".git").unwrap_or(name);
        if let Some(repo) = self.repo_or_redirect(owner, name).await? {
            return Ok(Some(GitTarget { repo, wiki: false }));
        }
        let Some(base) = name.strip_suffix(".wiki").filter(|b| !b.is_empty()) else { return Ok(None) };
        Ok(self.repo_or_redirect(owner, base).await?.map(|repo| GitTarget { repo, wiki: true }))
    }

    /// Where `target` is.
    pub(crate) fn target_path(&self, target: &GitTarget) -> PathBuf {
        if target.wiki { self.wiki_path(target.repo.id) } else { self.repo_path(&target.repo) }
    }

    /// Prepares running git for `target`, after the caller checked access:
    /// to receive a push from `pusher`, or to read. `None` when reading a
    /// wiki that doesn't exist yet; pushing creates it.
    pub async fn git_session(&self, target: &GitTarget, pusher: Option<&Pusher>) -> Result<Option<GitSession>> {
        let path = self.target_path(target);
        let Some(pusher) = pusher else {
            let there = !target.wiki || self.has_wiki(target.repo.id);
            return Ok(there.then(|| GitSession { path, env: Vec::new(), push: None }));
        };
        let room = self.reserve_storage(target.repo.owner_id, 1).await?;
        if target.wiki && !self.has_wiki(target.repo.id) {
            self.ensure_wiki(target.repo.id).await?;
        }
        let (env, push) = self.receive_push(target, pusher, room).await?;
        Ok(Some(GitSession { path, env, push: Some(push) }))
    }

    /// Handles what a push to the wiki of `repo` changed, and brought
    /// (`room` was held for that).
    pub(crate) async fn after_wiki_push(
        &self,
        repo: &Repo,
        pusher: Option<i64>,
        changes: Vec<RefChange>,
        room: Arc<Reservation>,
    ) {
        let pages = self
            .wiki_git(repo.id, move |g| {
                let Some((branch, _)) = wiki_tip(g)? else { return Ok(Vec::new()) };
                let name = format!("refs/heads/{branch}");
                match changes.into_iter().find(|c| c.name == name) {
                    Some(RefChange { old, new: Some(new), .. }) => page_changes(g, old, new),
                    _ => Ok(Vec::new()),
                }
            })
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(repo = repo.id, "looking for the pages a push to the wiki changed failed: {e}");
                Vec::new()
            });
        self.after_wiki_change(repo, pusher, pages, Some(room)).await;
    }
}

/// The branch web edits go to and its tip, if it exists.
fn wiki_tip(g: &GitRepo) -> keel_git::Result<Option<(String, Oid)>> {
    let Some(branch) = g.default_branch()? else { return Ok(None) };
    Ok(g.branch_tip(&branch).map(|tip| (branch, tip)))
}

/// Pages a push that moved the wiki's branch from `old` to `tip` changed;
/// none if there are more changes than pages are looked for in.
fn page_changes(g: &GitRepo, old: Option<Oid>, tip: Oid) -> keel_git::Result<Vec<WikiChange>> {
    let mut out = Vec::new();
    match old {
        None => {
            for f in g.files(tip, MAX_FILES)?.0 {
                if let Some(name) = name_of(&f.path) {
                    out.push(WikiChange { name: name.to_owned(), action: WikiAction::Created, commit: tip });
                }
            }
        }
        Some(old) => {
            let Some(diff) = g.changed_files(old, tip, MAX_FILES)? else { return Ok(out) };
            let before: HashSet<String> = pages_at(g, old)?.into_iter().map(|p| p.name.to_ascii_lowercase()).collect();
            for f in diff.changed {
                if let Some(name) = name_of(&f.path) {
                    let action = if before.contains(&name.to_ascii_lowercase()) { WikiAction::Edited } else { WikiAction::Created };
                    out.push(WikiChange { name: name.to_owned(), action, commit: tip });
                }
            }
            for path in diff.deleted {
                if let Some(name) = name_of(&path) {
                    out.push(WikiChange { name: name.to_owned(), action: WikiAction::Deleted, commit: tip });
                }
            }
        }
    }
    // A rename (delete + create of the same name) is an edit.
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|b, a| {
        let same = a.name == b.name;
        if same {
            a.action = WikiAction::Edited;
        }
        same
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_titles() {
        assert_eq!(page_name("  Getting   Started ").unwrap(), "Getting-Started");
        assert_eq!(page_title("Getting-Started"), "Getting Started");
        assert_eq!(page_name("C++ tips & tricks").unwrap(), "C++-tips-&-tricks");
        assert_eq!(page_name("_sidebar").unwrap(), "_sidebar");
        assert_eq!((page_name("README.md").unwrap(), page_name("Getting started .markdown").unwrap()), ("README".into(), "Getting-started".into()));
        for bad in ["", "  ", "a/b", ".hidden", "what?", "x#y", "_pages", "_new", ".md", &"a".repeat(101)] {
            assert!(page_name(bad).is_err(), "{bad}");
        }
        // Hyphens of a title are still there afterwards.
        for title in ["Notes - 2025", "A -- B", "-x", "x-", "- x", "a--b", "-", "---", "What - when - why", "Ä - ö"] {
            let name = page_name(title).unwrap();
            assert_eq!(page_name(&page_title(&name)).unwrap(), name, "{title}");
        }
        for title in ["Notes - 2025", "A -- B", "-x", "x-", "a--b", "What - when - why", "Ä - ö"] {
            assert_eq!(page_title(&page_name(title).unwrap()), title);
        }
        assert_eq!(page_title("half-time-"), "half time-");
        assert_eq!(name_of("docs/Setup.md"), Some("Setup"));
        assert_eq!(name_of("Home.markdown"), Some("Home"));
        assert_eq!(name_of("image.png"), None);
        assert_eq!(name_of(".md"), None);
    }

    #[tokio::test]
    async fn editing_pages() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        assert!(!core.has_wiki(repo.id));
        assert!(core.wiki_pages(repo.id).await.unwrap().is_empty());
        assert!(core.wiki_page(repo.id, "Home", None).await.unwrap().is_none());

        let edit = |page, title, text| WikiEdit { page, title, text, message: "", base: None };
        let home = core.save_wiki_page(&repo, &ada, edit(None, "Home", "Welcome\r\n")).await.unwrap();
        assert_eq!(home, "Home");
        assert!(core.has_wiki(repo.id));
        core.save_wiki_page(&repo, &ada, edit(None, "Getting Started", "Run it")).await.unwrap();
        let err = core.save_wiki_page(&repo, &ada, edit(None, "getting started", "")).await.unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "names ignore case");

        let page = core.wiki_page(repo.id, "home", None).await.unwrap().unwrap();
        assert_eq!((page.page.path.as_str(), page.text.as_str()), ("Home.md", "Welcome\n"));
        assert_eq!(page.last.as_ref().unwrap().summary, "Create Home");
        let names = |pages: Vec<WikiPage>| pages.into_iter().map(|p| p.name).collect::<Vec<_>>();
        assert_eq!(names(core.wiki_pages(repo.id).await.unwrap()), ["Home", "Getting-Started"]);

        // Conflicts: the page changed since the editor opened it.
        let base = page.commit;
        let at = |base| WikiEdit { page: Some("Home"), title: "Home", text: "Mine", message: "", base: Some(base) };
        core.save_wiki_page(&repo, &ada, edit(Some("Home"), "Home", "Theirs")).await.unwrap();
        assert!(matches!(core.save_wiki_page(&repo, &ada, at(base)).await, Err(Error::Conflict(_))));
        // Changes to other pages don't conflict.
        let base = core.wiki_page(repo.id, "Home", None).await.unwrap().unwrap().commit;
        core.save_wiki_page(&repo, &ada, edit(Some("Getting-Started"), "Getting Started", "Run it now")).await.unwrap();
        core.save_wiki_page(&repo, &ada, at(base)).await.unwrap();

        // Renaming, history, old revisions, deleting.
        let renamed = edit(Some("Getting-Started"), "Setup", "Run it now");
        assert_eq!(core.save_wiki_page(&repo, &ada, renamed).await.unwrap(), "Setup");
        assert!(core.wiki_page(repo.id, "Getting-Started", None).await.unwrap().is_none());
        let (_, log) = core.wiki_history(repo.id, "Home", 0, 10).await.unwrap().unwrap();
        assert_eq!(log.iter().map(|c| c.summary.as_str()).collect::<Vec<_>>(), ["Update Home", "Update Home", "Create Home"]);
        let old = core.wiki_page(repo.id, "Home", Some(log[2].id)).await.unwrap().unwrap();
        assert_eq!(old.text, "Welcome\n");
        assert!(core.wiki_page(repo.id, "Home", Some(Oid::from_str(&"1".repeat(40)).unwrap())).await.unwrap().is_none());
        core.delete_wiki_page(&repo, &ada, "setup").await.unwrap();
        assert_eq!(names(core.wiki_pages(repo.id).await.unwrap()), ["Home"]);
        assert!(core.delete_wiki_page(&repo, &ada, "setup").await.is_err());

        // The feed has the changes; deleting the repository deletes the wiki.
        let feed = core.feed(&ada, None, 50).await.unwrap();
        assert!(feed.iter().any(|e| e.kind == "wiki" && e.details()["pages"][0]["action"] == "deleted"));
        core.delete_repo(&repo).await.unwrap();
        // The maintenance after the last changes may still be under way, and
        // clean up after itself.
        for _ in 0..500 {
            if !core.wiki_path(repo.id).exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the wiki is still there");
    }

    #[test]
    fn finding_pages() {
        let pages = |names: &[&str]| names.iter().map(|n| WikiPage { name: (*n).to_owned(), path: format!("{n}.md") }).collect::<Vec<_>>();
        let found = |all: &[&str], name: &str| find_page(&pages(all), name).map(|p| p.name.clone());
        let is = |all: &[&str], name: &str, page: &str| assert_eq!(found(all, name).as_deref(), Some(page), "{name} in {all:?}");
        let all = ["Getting Started", "Getting-Started", "getting--started", "Notes---2025", "README.md", "README", "C#"];
        for name in all {
            is(&all, name, name);
        }
        is(&all, "getting started", "Getting Started");
        is(&all, "Getting-Started.md", "Getting-Started");
        is(&all, "Notes - 2025", "Notes---2025");
        is(&all, "Notes 2025", "Notes---2025");
        is(&all, "Notes‐2025.markdown", "Notes---2025");
        is(&["Getting Started"], "Getting-Started", "Getting Started");
        is(&["a--b", "a-b"], "a b", "a-b");
        assert_eq!(found(&all, "Notes"), None);
        assert_eq!(found(&["-", "--"], " "), None);
        assert_eq!(found(&["a"], ""), None);
    }

    /// Saving a page changes nothing that the person didn't.
    #[tokio::test]
    async fn pages_that_take_git() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.ensure_wiki(repo.id).await.unwrap();
        let dir = core.wiki_path(repo.id);
        let git = |args: &[&str], input: &str| crate::file_edits::tests::git(&dir, args, input);
        let blob = |text: &str| git(&["hash-object", "-w", "--stdin"], text);
        let latin = {
            std::fs::write(dir.join("latin"), b"gr\xfcn").unwrap();
            git(&["hash-object", "-w", "latin"], "")
        };
        let folder = git(&["mktree"], &format!("100644 blob {}\tx\n", blob("x")));
        let entries = [
            format!("100644 blob {}\tdos.md", blob("a\r\nb\nc\r\n")),
            format!("100644 blob {}\tunix.md", blob("a\nb\n")),
            format!("100644 blob {latin}\tlatin.md"),
            format!("100644 blob {}\tmac.md", blob("a\rb")),
            format!("120000 blob {}\tlink.md", blob("dos.md")),
            format!("100644 blob {}\t\"gr\\374n.md\"", blob("named")),
            format!("040000 tree {folder}\tfolder.md"),
        ];
        let top = git(&["mktree"], &entries.map(|e| e + "\n").concat());
        let commit = git(&["commit-tree", "-m", "pages", &top], "");
        git(&["update-ref", "refs/heads/main", &commit], "");
        let edit = |page, text| WikiEdit { page, title: page.unwrap_or("Folder"), text, message: "", base: None };
        for (page, sent, saved) in [("dos", "a\r\nb\r\nd", "a\r\nb\r\nd"), ("unix", "a\r\nc\r\n", "a\nc")] {
            assert_eq!(core.wiki_page(repo.id, page, None).await.unwrap().unwrap().fixed, None);
            core.save_wiki_page(&repo, &ada, edit(Some(page), sent)).await.unwrap();
            assert_eq!(git(&["show", &format!("main:{page}.md")], ""), saved);
        }
        let before = git(&["rev-parse", "main"], "");
        for (page, why) in [
            ("latin", "its text isn't in UTF-8, and would be changed"),
            ("mac", "its line endings would be changed"),
            ("link", "it's a symbolic link to another file"),
            ("gr\u{FFFD}n", "its name isn't in UTF-8"),
        ] {
            assert_eq!(core.wiki_page(repo.id, page, None).await.unwrap().unwrap().fixed, Some(why));
            let err = core.save_wiki_page(&repo, &ada, edit(Some(page), "x")).await.unwrap_err();
            assert!(matches!(&err, Error::Invalid(is) if is.contains(why)), "{page}: {err:?}");
        }
        let err = core.delete_wiki_page(&repo, &ada, "gr\u{FFFD}n").await.unwrap_err();
        assert!(matches!(&err, Error::Invalid(why) if why.contains("takes git")), "{err:?}");
        let err = core.save_wiki_page(&repo, &ada, WikiEdit { title: "folder", ..edit(None, "x") }).await.unwrap_err();
        assert!(matches!(&err, Error::Invalid(why) if why.starts_with("There already is")), "{err:?}");
        assert_eq!(git(&["rev-parse", "main"], ""), before);
        // Someone deletes a page while somebody changes it.
        core.delete_wiki_page(&repo, &ada, "dos").await.unwrap();
        assert!(matches!(core.save_wiki_page(&repo, &ada, edit(Some("dos"), "x")).await, Err(Error::Conflict(_))));
    }

    /// Names that only a push can make, or that titles make in two ways.
    #[tokio::test]
    async fn pages_keep_their_names() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.ensure_wiki(repo.id).await.unwrap();
        let g = GitRepo::open(&core.wiki_path(repo.id)).unwrap();
        let who = Identity::new("ada", "ada@example.com");
        let long = "x".repeat(120);
        let names = ["Getting Started", " two  spaces ", "C#", "What?", "100%", "[Draft]", ".hidden", "Notes---2025", "-x", "README.md", &long, "a\\b:c"];
        let paths: Vec<String> = names.iter().map(|n| format!("docs/{n}.md")).collect();
        let files: Vec<(&str, Option<&[u8]>)> = paths.iter().map(|p| (p.as_str(), Some(&b"text"[..]))).collect();
        g.commit_files(WIKI_BRANCH, None, &files, "Pages", &who).unwrap();
        for name in names {
            let page = core.wiki_page(repo.id, name, None).await.unwrap().unwrap().page;
            assert_eq!(page.name, name);
            // As a form sends it, unchanged, or with what browsers leave out.
            let title = page.title();
            let edit = |title, text| WikiEdit { page: Some(name), title, text, message: "", base: None };
            assert_eq!(core.save_wiki_page(&repo, &ada, edit(&title, "other")).await.unwrap(), name);
            assert_eq!(core.save_wiki_page(&repo, &ada, edit(&format!(" {} ", as_shown(&title)), "more")).await.unwrap(), name);
            let saved = core.wiki_page(repo.id, name, None).await.unwrap().unwrap();
            assert_eq!((saved.page.path, saved.text.as_str()), (format!("docs/{name}.md"), "more"));
        }
        let edit = |page, title| WikiEdit { page, title, text: "x", message: "", base: None };
        // Other titles follow the rules.
        assert!(core.save_wiki_page(&repo, &ada, edit(Some("C#"), "C# again")).await.is_err());
        assert_eq!(core.save_wiki_page(&repo, &ada, edit(Some("C#"), "C sharp")).await.unwrap(), "C-sharp");
        assert_eq!(core.wiki_page(repo.id, "C sharp", None).await.unwrap().unwrap().page.path, "docs/C-sharp.md");
        // Two pages don't get the same title.
        for (page, title) in [(None, "getting started"), (Some("-x"), "Getting  Started"), (None, "Notes - 2025.md"), (None, "-x")] {
            let err = core.save_wiki_page(&repo, &ada, edit(page, title)).await.unwrap_err();
            assert!(matches!(&err, Error::Invalid(why) if why.starts_with("There already is a page")), "{title}: {err}");
        }
        assert_eq!(core.save_wiki_page(&repo, &ada, edit(None, "Notes 2025")).await.unwrap(), "Notes-2025", "not the same as “Notes - 2025”");
        // Changing and deleting don't guess which page is meant.
        core.delete_wiki_page(&repo, &ada, "notes-2025").await.unwrap();
        assert_eq!(core.wiki_page(repo.id, "Notes-2025", None).await.unwrap().unwrap().page.name, "Notes---2025");
        assert!(core.delete_wiki_page(&repo, &ada, "Notes-2025").await.is_err());
        assert!(core.save_wiki_page(&repo, &ada, edit(Some("Notes-2025"), "Notes 2025")).await.is_err());
        for name in names.iter().filter(|n| **n != "C#") {
            core.delete_wiki_page(&repo, &ada, name).await.unwrap();
        }
        let left: Vec<String> = core.wiki_pages(repo.id).await.unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(left, ["C-sharp"]);
    }

    #[tokio::test]
    async fn many_pages() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.ensure_wiki(repo.id).await.unwrap();
        let g = GitRepo::open(&core.wiki_path(repo.id)).unwrap();
        let who = Identity::new("ada", "ada@example.com");
        let commit = |tip: Option<Oid>, files: &[(String, Option<&'static str>)]| {
            let files: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, t)| (p.as_str(), t.map(str::as_bytes))).collect();
            g.commit_files(WIKI_BRANCH, tip, &files, "Pages", &who).unwrap()
        };
        let pages: Vec<_> = (0..HOOK_PAGES + 10).map(|i| (format!("Page-{i:03}.md"), Some("text"))).collect();
        let first = commit(None, &pages);
        let changes = page_changes(&g, None, first).unwrap();
        assert_eq!(changes.len(), pages.len());
        assert!(changes.iter().all(|c| c.action == WikiAction::Created));
        let second = [("page-001.md", Some("other case")), ("Page-002.md", None), ("New.md", Some("new")), ("image.png", Some(""))];
        let second = commit(Some(first), &second.map(|(p, t)| (p.to_owned(), t)));
        let found: Vec<_> = page_changes(&g, Some(first), second).unwrap().into_iter().map(|c| (c.name, c.action)).collect();
        assert_eq!(found, [
            ("New".to_owned(), WikiAction::Created),
            ("Page-002".to_owned(), WikiAction::Deleted),
            ("page-001".to_owned(), WikiAction::Edited),
        ]);

        // The feed says how many there are, and has the first ones.
        core.after_wiki_change(&repo, Some(ada.id), changes, None).await;
        let feed = core.feed(&ada, None, 50).await.unwrap();
        let details = feed.iter().find(|e| e.kind == "wiki").unwrap().details();
        assert_eq!(details["count"], pages.len());
        assert_eq!(details["pages"].as_array().unwrap().len(), FEED_PAGES);
    }

    #[tokio::test]
    async fn git_targets() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let t = core.git_target("ada", "engine.git").await.unwrap().unwrap();
        assert!(!t.wiki);
        let w = core.git_target("ada", "engine.wiki.git").await.unwrap().unwrap();
        assert!(w.wiki && w.repo.id == repo.id);
        assert!(core.git_target("ada", ".wiki").await.unwrap().is_none());
        assert!(core.git_session(&w, None).await.unwrap().is_none(), "no wiki yet");
        let session = core.git_session(&w, Some(&Pusher::Password(ada.id))).await.unwrap().unwrap();
        assert_eq!(session.path, core.wiki_path(repo.id));
        assert!(core.git_session(&w, None).await.unwrap().is_some());
    }
}
