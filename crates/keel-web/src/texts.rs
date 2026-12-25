//! Texts people write (comments, descriptions, READMEs, wiki pages), as
//! HTML.
//!
//! Anybody can write them, and a page can show many. So they're rendered
//! away from the threads that answer requests, for a few pages at once, and
//! what comes out is kept: by the text itself and by where its links go, so
//! that an edited text is simply another one. What's too much work is shown
//! as it was written, and what makes a page too long is left out.

use std::sync::Arc;
use std::time::{Duration, Instant};

use keel_core::Repo;
use moka::sync::Cache;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::error::{AppError, AppResult};
use crate::markdown::{Kind, Links, is_markdown, markdown};
use crate::render;
use crate::repo::{encode_path, with_git};
use crate::AppState;

/// How many bytes of HTML a comment, a description or a note may become.
/// Ordinary text becomes three times as long, issue references twenty times.
const MAX_TEXT_HTML: usize = 1024 * 1024;
/// And a file of a repository or a page of a wiki.
const MAX_DOCUMENT_HTML: usize = 8 * 1024 * 1024;
/// And all comments, descriptions or notes on a page.
const MAX_PAGE_HTML: usize = 4 * 1024 * 1024;
/// How long rendering those may take. Most pages take a few milliseconds.
const MAX_PAGE_TIME: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 2 });
/// How long a page waits for its turn.
const MAX_WAIT: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(3) };
/// How much HTML is kept.
const MAX_KEPT: u64 = 64 * 1024 * 1024;

const TOO_COMPLEX: &str = "This is too complex to show with its formatting.";
const TOO_BUSY: &str = "The server is busy, so this is shown without its formatting. Try again in a moment.";

type Key = [u8; 32];

pub(crate) struct Texts {
    kept: Cache<Key, Arc<str>>,
    /// A job can take 200 MB while it runs.
    slots: Arc<Semaphore>,
}

impl Texts {
    pub(crate) fn new() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            kept: Cache::builder().max_capacity(MAX_KEPT).weigher(|_, html: &Arc<str>| (html.len() + 100) as u32).build(),
            slots: Arc::new(Semaphore::new(cores.div_ceil(2).min(4))),
        }
    }

    /// How many are kept.
    pub(crate) fn count(&self) -> u64 {
        self.kept.entry_count()
    }

    /// How many bytes they take, and may take.
    pub(crate) fn size(&self) -> (u64, u64) {
        (self.kept.weighted_size(), MAX_KEPT)
    }
}

/// A text to render.
#[derive(Clone, Debug)]
pub(crate) enum Text {
    Simple(String),
    /// A comment on a line of a diff. What it suggests is shown as a change
    /// to that line, if it's known.
    OnLine(String, Option<String>),
}

impl Text {
    fn source(&self) -> &str {
        match self {
            Self::Simple(source) | Self::OnLine(source, _) => source,
        }
    }
}

/// The text of an entry in a list: its HTML, or only its beginning, as it
/// was written, where the page is long enough already.
#[derive(Default)]
pub(crate) enum Listed {
    #[default]
    Empty,
    Html(Arc<str>),
    Beginning(String),
}

impl Listed {
    pub(crate) fn html(&self) -> Option<&str> {
        match self {
            Self::Html(html) => Some(html),
            _ => None,
        }
    }

    pub(crate) fn beginning(&self) -> Option<&str> {
        match self {
            Self::Beginning(text) => Some(text),
            _ => None,
        }
    }
}

/// How many characters that is.
const BEGINNING: usize = 300;

fn beginning(text: &str) -> String {
    match text.trim().char_indices().nth(BEGINNING) {
        Some((end, _)) => format!("{}…", text.trim()[..end].trim_end()),
        None => text.trim().to_owned(),
    }
}

/// Renders the texts of a page: Markdown, by what its links mean, or (for
/// `None`) text that isn't.
#[derive(Clone)]
pub(crate) struct Renderer(Option<Arc<Links>>);

impl Renderer {
    /// For comments, descriptions and notes in a repository: links go into
    /// its default branch, `#1` and `@name` to its issues and to people.
    pub(crate) async fn new(state: &AppState, repo: &Repo) -> AppResult<Self> {
        let repo_url = format!("/{}/{}", repo.owner, repo.name);
        let branch = with_git(state, repo, |g| Ok(g.default_branch()?.unwrap_or_else(|| "main".into()))).await?;
        let branch = encode_path(&branch);
        let (pages, files) = (format!("{repo_url}/blob/{branch}"), format!("{repo_url}/raw/{branch}"));
        Ok(Self::with(Links { pages, files, repo: repo_url, ..Links::default() }))
    }

    /// For notes that don't belong to a repository.
    pub(crate) fn outside_repo() -> Self {
        Self::with(Links::default())
    }

    /// For the file `name` in the folder `dir`, and links to `pages` and
    /// `files` followed by a path.
    pub(crate) fn file(name: &str, pages: String, files: String, dir: &str) -> Self {
        if !is_markdown(name) {
            return Self(None);
        }
        Self::with(Links { kind: Kind::File, pages, files, dir: dir.to_owned(), ..Links::default() })
    }

    /// For wiki pages: links to `pages` and `files` followed by a name.
    pub(crate) fn wiki(pages: String, files: String) -> Self {
        Self::with(Links { kind: Kind::Wiki, pages, files, ..Links::default() })
    }

    fn with(links: Links) -> Self {
        Self(Some(Arc::new(links)))
    }

    /// All that the HTML of a text depends on; for `id`, see [`Self::all`].
    fn key(&self, id: i64, text: &Text) -> Key {
        let (kind, places) = match self.0.as_deref() {
            Some(l) => (l.kind as u8, [l.pages.as_str(), &l.files, &l.dir, &l.repo]),
            None => (u8::MAX, [""; 4]),
        };
        let line = match text {
            Text::Simple(_) => ["no line", ""],
            Text::OnLine(_, None) => ["some line", ""],
            Text::OnLine(_, Some(line)) => ["this line", line],
        };
        let mut hash = Sha256::new();
        hash.update([kind]);
        hash.update(id.to_le_bytes());
        for part in places.into_iter().chain(line).chain([text.source()]) {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        hash.finalize().into()
    }

    /// Renders a text, however long it takes; that's limited.
    fn render(&self, id: i64, text: &Text) -> String {
        let source = text.source();
        let Some(links) = &self.0 else { return format!("<pre class=\"plain-doc\">{}</pre>", render::escape(source)) };
        // No heading has a "." in its id.
        let ids = if id == 0 { String::new() } else { format!("{id}.") };
        let max = if links.kind == Kind::Comment { MAX_TEXT_HTML } else { MAX_DOCUMENT_HTML };
        let markdown = |source: &str, max: usize| markdown(source, links, &ids, max);
        let html = match text {
            Text::Simple(_) => markdown(source, max),
            Text::OnLine(_, line) => crate::pulls::render_with_suggestions(source, line.as_deref(), max, &markdown),
        };
        html.unwrap_or_else(|| render::as_written(source, TOO_COMPLEX))
    }

    /// The HTML of one text, which is what the page is about.
    pub(crate) async fn one(&self, state: &AppState, text: String) -> AppResult<Arc<str>> {
        self.numbered(state, 0, text).await
    }

    /// The HTML of a text with a number, see [`Self::all`].
    pub(crate) async fn numbered(&self, state: &AppState, id: i64, text: String) -> AppResult<Arc<str>> {
        let found = self.up_to(usize::MAX, state, vec![(id, Text::Simple(text))]).await?;
        Ok(found.into_iter().next().flatten().unwrap_or_default())
    }

    /// The HTML of all texts on a page; `None` for those that are left out,
    /// because the ones before them already make the page long enough. The
    /// first never is. Each comes with a number that no other there has: it
    /// keeps the places in it (headings, footnotes) apart from theirs. 0 is
    /// for the text that the page is about: links from elsewhere lead there.
    pub(crate) async fn all(&self, state: &AppState, texts: Vec<(i64, Text)>) -> AppResult<Vec<Option<Arc<str>>>> {
        self.up_to(MAX_PAGE_HTML, state, texts).await
    }

    /// The texts of a list's entries, with their numbers (see
    /// [`Self::all`]).
    pub(crate) async fn list(&self, state: &AppState, texts: Vec<(i64, String)>) -> AppResult<Vec<Listed>> {
        let is_empty = |text: &String| text.trim().is_empty();
        let there: Vec<(i64, Text)> =
            texts.iter().filter(|(_, text)| !is_empty(text)).map(|(id, text)| (*id, Text::Simple(text.clone()))).collect();
        let mut html = self.all(state, there).await?.into_iter();
        Ok(texts
            .into_iter()
            .map(|(_, text)| {
                if is_empty(&text) {
                    return Listed::Empty;
                }
                html.next().flatten().map_or_else(|| Listed::Beginning(beginning(&text)), Listed::Html)
            })
            .collect())
    }

    async fn up_to(&self, max: usize, state: &AppState, texts: Vec<(i64, Text)>) -> AppResult<Vec<Option<Arc<str>>>> {
        let texts: Vec<(Key, i64, Text)> = texts.into_iter().map(|(id, text)| (self.key(id, &text), id, text)).collect();
        let found: Vec<Option<Arc<str>>> = texts.iter().map(|(key, ..)| state.texts.kept.get(key)).collect();
        if found.iter().all(Option::is_some) {
            return Ok(that_fit(max, found));
        }
        let turn = tokio::time::timeout(MAX_WAIT, state.texts.slots.clone().acquire_owned()).await;
        let Ok(turn) = turn else {
            let plain = |text: &Text| render::as_written(text.source(), TOO_BUSY).into();
            return Ok(that_fit(max, found.into_iter().zip(&texts).map(|(html, (.., text))| Some(html.unwrap_or_else(|| plain(text))))));
        };
        let turn = turn.map_err(|e| AppError::Internal(e.into()))?;
        let (this, state) = (self.clone(), state.clone());
        // Who asked may go away: it goes on to its end, and keeps its turn
        // until then.
        let html = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            let started = Instant::now();
            let html = texts.iter().enumerate().map(|(n, (key, id, text))| {
                // Another page may have had it rendered meanwhile.
                if let Some(html) = state.texts.kept.get(key) {
                    return Some(html);
                }
                if n > 0 && started.elapsed() > MAX_PAGE_TIME {
                    return None;
                }
                let html: Arc<str> = this.render(*id, text).into();
                state.texts.kept.insert(*key, html.clone());
                Some(html)
            });
            that_fit(max, html)
        })
        .await?;
        Ok(html)
    }
}

/// Leaves out what's longer than what's left of `max` bytes, but not the
/// first.
fn that_fit(max: usize, html: impl IntoIterator<Item = Option<Arc<str>>>) -> Vec<Option<Arc<str>>> {
    let mut left = max;
    html.into_iter()
        .enumerate()
        .map(|(n, html)| {
            let html = html.filter(|html| n == 0 || html.len() <= left)?;
            left = left.saturating_sub(html.len());
            Some(html)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn state(name: &str) -> (AppState, Repo, crate::tests::Scratch) {
        crate::tests::scratch_state(&format!("texts-{name}"), &[("a", "1\n")]).await
    }

    fn simple(text: impl Into<String>) -> Text {
        Text::Simple(text.into())
    }

    #[tokio::test]
    async fn texts_are_rendered_once() {
        let (state, repo, _dir) = state("once").await;
        let comments = Renderer::new(&state, &repo).await.unwrap();
        let html = comments.one(&state, "See #1 and [a](a).".into()).await.unwrap();
        let base = format!("/{}/{}", repo.owner, repo.name);
        assert!(html.contains(&format!("{base}/issues/1\"")) && html.contains(&format!("{base}/blob/main/a\"")), "{html}");
        let again = Renderer::new(&state, &repo).await.unwrap().one(&state, "See #1 and [a](a).".into()).await.unwrap();
        assert!(Arc::ptr_eq(&html, &again), "kept");
        // The same text means something else elsewhere.
        let note = Renderer::outside_repo().one(&state, "See #1 and [a](a).".into()).await.unwrap();
        assert!(note.contains("See #1 and") && !note.contains(&base), "{note}");
        let (blob, raw) = (|| "/x/blob".to_owned(), || "/x/raw".to_owned());
        let file = Renderer::file("b.md", blob(), raw(), "docs").one(&state, "[a](a)".into()).await.unwrap();
        assert!(file.contains("\"/x/blob/docs/a\""), "{file}");
        assert!(!Renderer::file("b.md", blob(), raw(), "").one(&state, "[a](a)".into()).await.unwrap().contains("docs"));
        assert_eq!(&*Renderer::file("b.txt", blob(), raw(), "").one(&state, "[a](a)".into()).await.unwrap(), "<pre class=\"plain-doc\">[a](a)</pre>");
        let wiki = Renderer::wiki("/x/wiki".into(), raw()).one(&state, "[[A b]]".into()).await.unwrap();
        assert!(wiki.contains("\"/x/wiki/A-b\""), "{wiki}");
    }

    #[tokio::test]
    async fn suggestions_know_their_line() {
        let (state, repo, _dir) = state("lines").await;
        let comments = Renderer::new(&state, &repo).await.unwrap();
        let body = || "```suggestion\nnew\n```".to_owned();
        let texts = [Text::OnLine(body(), Some("old".into())), Text::OnLine(body(), Some("older".into())), Text::OnLine(body(), None), simple(body())];
        let texts = (1..).zip(texts).collect();
        let html: Vec<Arc<str>> = comments.all(&state, texts).await.unwrap().into_iter().flatten().collect();
        assert!(html[0].contains(">old<") && html[1].contains(">older<"), "{html:?}");
        assert!(html[2].contains("suggestion-head") && !html[2].contains("old"), "{html:?}");
        assert!(!html[3].contains("suggestion-head"), "{html:?}");
    }

    #[tokio::test]
    async fn long_pages_leave_texts_out() {
        let (state, _, _dir) = state("long").await;
        let notes = Renderer::outside_repo();
        // Each becomes a little more than 60,000 bytes.
        let texts = |n: usize| (0..n as i64).map(|n| (n, simple(format!("{n}{}", "x".repeat(60_000))))).collect::<Vec<_>>();
        let shown = |html: Vec<Option<Arc<str>>>| html.iter().map(Option::is_some).collect::<Vec<_>>();
        let fit = MAX_PAGE_HTML / 60_010;
        let html = shown(notes.all(&state, texts(fit + 20)).await.unwrap());
        assert!(html[..fit - 1].iter().all(|shown| *shown) && html[fit + 1..].iter().all(|shown| !shown), "{html:?}");
        assert_eq!(shown(notes.all(&state, texts(fit + 20)).await.unwrap()), html, "just as if they weren't kept");
        // What comes later can still fit, and the first always does.
        assert_eq!(that_fit(10, ["a long one".into(), "x".into()].map(Some)).len(), 2);
        assert_eq!(shown(that_fit(3, ["a long one".into(), "x".into()].map(Some))), [true, false]);
        assert_eq!(shown(that_fit(3, ["a".into(), "a long one".into(), "x".into()].map(Some))), [true, false, true]);
        assert_eq!(shown(that_fit(3, [Some("a".into()), None, Some("x".into())])), [true, false, true]);

        // In a list, those are shown with their beginning.
        let long = format!("{}.", "word ".repeat(12_000));
        let mut list = vec![String::new(), long.clone(), " \n".into()];
        list.extend((0..fit + 20).map(|n| format!("{n} {long}")));
        let list = notes.list(&state, (0..).zip(list).collect()).await.unwrap();
        assert!(matches!(list[0], Listed::Empty) && list[1].html().is_some() && matches!(list[2], Listed::Empty));
        let last = list.last().unwrap().beginning().unwrap();
        assert!(last.starts_with(&format!("{} word word", fit + 19)) && last.ends_with('…') && last.len() < 400, "{last}");
        assert_eq!((beginning(" short "), beginning(&"é".repeat(301))), ("short".to_owned(), format!("{}…", "é".repeat(300))));
    }

    #[tokio::test]
    async fn what_cannot_be_rendered_is_shown_as_written() {
        let (state, _, _dir) = state("written").await;
        let html = Renderer::outside_repo().one(&state, "> ".repeat(30_000)).await.unwrap();
        assert!(html.contains(TOO_COMPLEX) && html.contains("&gt; &gt; "), "{}", &html[..200]);
        // Nor when all turns are taken; then it isn't kept.
        let turns = state.texts.slots.clone().acquire_many_owned(state.texts.slots.available_permits() as u32).await.unwrap();
        let html = Renderer::outside_repo().one(&state, "*a*".into()).await.unwrap();
        assert!(html.contains(TOO_BUSY) && html.contains(">*a*</pre>"), "{html}");
        drop(turns);
        assert_eq!(&*Renderer::outside_repo().one(&state, "*a*".into()).await.unwrap(), "<p><em>a</em></p>\n");
    }
}
