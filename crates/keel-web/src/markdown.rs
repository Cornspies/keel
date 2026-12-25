//! Markdown (comments, READMEs, wiki pages, release notes) as HTML.
//!
//! Anybody can write it, so what comes out is cleaned: only tags, attributes
//! and addresses that are known to be harmless are left. Its links are made
//! to lead where they're meant to: relative ones into the repository,
//! `#install` to a heading of the same text, `#12` and `@name` to issues and
//! people. Most of that happens while the HTML is cleaned and after it, so
//! that it's the same for Markdown and for HTML in it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use percent_encoding::percent_decode_str;
use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag, TagEnd, TextMergeWithOffset};
use regex::Regex;

use crate::repo::{encode_path, extension};

const OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_FOOTNOTES)
    .union(Options::ENABLE_HEADING_ATTRIBUTES);

/// Prefixed to ids in rendered Markdown, so that they can't take the
/// page's own (as on GitHub).
const ID_PREFIX: &str = "user-content-";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Kind {
    /// A comment, a description or a note.
    #[default]
    Comment,
    /// A file of a repository. An address with a slash in front starts at
    /// the root of the repository there, as on GitHub, not of the site.
    File,
    /// A page of a wiki, where `[[Page]]` or `[[Text|Page]]` is a link.
    Wiki,
}

/// What a text is, and so what its links mean.
#[derive(Debug, Default)]
pub(crate) struct Links {
    pub kind: Kind,
    /// What relative links lead into, e.g. `/ada/engine/blob/main`.
    pub pages: String,
    /// What relative images lead into, e.g. `/ada/engine/raw/main`.
    pub files: String,
    /// The folder in there that both start in, e.g. `docs`.
    pub dir: String,
    /// The repository whose issues `#12` means, e.g. `/ada/engine`. If it's
    /// empty, that stays text, and so does `@name`.
    pub repo: String,
}

/// Renders Markdown to at most `max` bytes of HTML; `None` if that's too
/// little, or it's too much work. `ids` keeps the ids in it apart from those
/// of other texts on the same page: all of them begin with it.
pub(crate) fn markdown(src: &str, links: &Arc<Links>, ids: &str, max: usize) -> Option<String> {
    let options = if links.kind == Kind::Wiki { OPTIONS | Options::ENABLE_WIKILINKS } else { OPTIONS };
    let events = with_addresses(src, Parser::new_ext(src, options).into_offset_iter(), &links.repo);
    let events = wiki_links(events, &links.pages).map(|event| match event {
        // A note called "1" isn't the heading "1".
        Event::FootnoteReference(name) => Event::FootnoteReference(format!("fn-{name}").into()),
        Event::Start(Tag::FootnoteDefinition(name)) => Event::Start(Tag::FootnoteDefinition(format!("fn-{name}").into())),
        event => event,
    });
    let mut out = Limited { html: String::new(), max };
    pulldown_cmark::html::write_html_fmt(&mut out, events).ok()?;
    if !crate::html_cost::is_fine(&out.html, max) {
        return None;
    }
    let mut html = out.html;
    if html.contains("<table>") {
        // The page's policy forbids styles.
        for side in ["left", "center", "right"] {
            html = html.replace(&format!(" style=\"text-align: {side}\">"), &format!(" align=\"{side}\">"));
        }
    }
    let prefix = format!("{ID_PREFIX}{ids}");
    // It can get longer still: images get addresses of the image proxy, and
    // headings get ids.
    Some(with_anchors(&clean(&html, links, &prefix), &prefix)).filter(|html| html.len() <= max)
}

/// HTML that ends in an error where it gets longer than `max`.
struct Limited {
    html: String,
    max: usize,
}

impl std::fmt::Write for Limited {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if s.len() > self.max - self.html.len() {
            return Err(std::fmt::Error);
        }
        self.html.push_str(s);
        Ok(())
    }
}

/// Removes anything unsafe (scripts, event handlers, unknown tags), and
/// makes links and images lead where they should.
fn clean(html: &str, links: &Arc<Links>, prefix: &str) -> String {
    let links = links.clone();
    let mut builder = ammonia::Builder::default();
    builder
        // Task lists: whatever an `<input>` was, it's left a disabled checkbox.
        .add_tags(["input"])
        .add_tag_attributes("input", ["checked"])
        .set_tag_attribute_value("input", "type", "checkbox")
        .set_tag_attribute_value("input", "disabled", "")
        .add_allowed_classes("sup", ["footnote-reference", "footnote-definition-label"])
        .add_allowed_classes("div", ["footnote-definition"])
        // What links can lead to.
        .add_generic_attributes(["id"])
        .add_tag_attributes("a", ["name"])
        .id_prefix(Some(prefix));
    // How logos and titles are centred.
    for tag in ["div", "h1", "h2", "h3", "h4", "h5", "h6", "p"] {
        builder.add_tag_attributes(tag, ["align"]);
    }
    let named = prefix.to_owned();
    builder.attribute_filter(move |element, attribute, value| match (element, attribute) {
        ("a", "href") => Some(links.page(value)),
        ("a", "name") => Some(format!("{named}{value}").into()),
        ("img", "src") => links.image(value).map(Cow::Owned),
        // Its images would load directly, not through the proxy `src` uses.
        ("img", "srcset") => None,
        _ => Some(value.into()),
    });
    builder.clean(html).to_string()
}

impl Links {
    /// Where a link leads.
    fn page<'u>(&self, address: &'u str) -> Cow<'u, str> {
        let Some(page) = self.resolve(&self.pages, address) else { return address.into() };
        // To a heading of another text, whose ids have that prefix as well.
        match page.split_once('#') {
            Some((page, place)) if self.has_headings(page) && !place.is_empty() && !place.starts_with(ID_PREFIX) => {
                format!("{page}#{ID_PREFIX}{place}").into()
            }
            _ => page.into(),
        }
    }

    /// Whether `page`, which a link here leads to, shows Markdown.
    fn has_headings(&self, page: &str) -> bool {
        self.kind == Kind::Wiki || is_markdown(page.rsplit('/').next().unwrap_or_default())
    }

    /// Where an image is loaded from, unless it can't be one.
    fn image(&self, address: &str) -> Option<String> {
        crate::images::img_src(self.resolve(&self.files, address).as_deref().unwrap_or(address))
    }

    /// What a relative address means in this text; `folder` is what it leads
    /// into. `None` for others: they're complete already.
    fn resolve(&self, folder: &str, address: &str) -> Option<String> {
        // Browsers ignore these characters, and read `\` as `/`.
        let address = address.trim_matches(|c: char| c <= ' ').replace(['\t', '\n', '\r'], "");
        let (path, rest) = address.split_at(address.find(['?', '#']).unwrap_or(address.len()));
        let from_root = path.starts_with(['/', '\\']);
        let elsewhere = from_root && (self.kind != Kind::File || path[1..].starts_with(['/', '\\']));
        if path.is_empty() || elsewhere || has_scheme(path) {
            return None;
        }
        // `/ada/engine/blob/main`: a branch counts as one folder, even if
        // its name has slashes.
        let mut parts: Vec<Cow<'_, str>> = folder.splitn(5, '/').skip(1).map(Cow::from).collect();
        if !from_root {
            parts.extend(self.dir.split('/').filter(|dir| !dir.is_empty()).map(|dir| encode_path(dir).into()));
        }
        for part in path.split(['/', '\\']) {
            match part.to_ascii_lowercase().replace("%2e", ".").as_str() {
                "" | "." => {}
                // Above the repository's root it goes on in the address, as
                // on GitHub: `../../issues` are the project's issues.
                ".." => drop(parts.pop()),
                _ => parts.push(part.into()),
            }
        }
        Some(format!("/{}{rest}", parts.join("/")))
    }
}

pub(crate) fn is_markdown(name: &str) -> bool {
    matches!(extension(name).as_str(), "md" | "markdown")
}

/// Whether an address begins with a scheme, like `https:` or `tel:`.
fn has_scheme(address: &str) -> bool {
    address.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    })
}

/// A wiki link's target: the page `name` (spaces as in titles), maybe
/// with an `#anchor`.
fn wiki_href(wiki_url: &str, target: &str) -> String {
    let (name, anchor) = target.split_once('#').unwrap_or((target, ""));
    let name = name.split_whitespace().collect::<Vec<_>>().join("-");
    // As written, or the way the page shows it: `[[Setup#Install it]]`.
    let anchor = if anchor.contains(char::is_whitespace) { slug(anchor.trim()) } else { anchor.to_owned() };
    match (name.as_str(), anchor.as_str()) {
        ("", anchor) => format!("#{anchor}"),
        (name, "") => format!("{wiki_url}/{}", encode_path(&name.replace('/', "-"))),
        (name, anchor) => format!("{wiki_url}/{}#{ID_PREFIX}{anchor}", encode_path(&name.replace('/', "-"))),
    }
}

/// Resolves wiki links. pulldown-cmark reads `[[a|b]]` the Obsidian way
/// (page `a`, text `b`); wikis from GitHub mean the opposite.
fn wiki_links<'a>(mut events: impl Iterator<Item = Event<'a>>, wiki_url: &str) -> impl Iterator<Item = Event<'a>> {
    // The rest of a link.
    let mut link = VecDeque::new();
    std::iter::from_fn(move || {
        if let Some(event) = link.pop_front() {
            return Some(event);
        }
        let event = events.next()?;
        let Event::Start(Tag::Link { link_type: LinkType::WikiLink { has_pothole }, dest_url, title, id }) = event else {
            return Some(event);
        };
        let mut inner = Vec::new();
        for e in events.by_ref() {
            if matches!(e, Event::End(TagEnd::Link)) {
                break;
            }
            inner.push(e);
        }
        let (target, text) = if has_pothole {
            let target: String = inner
                .iter()
                .filter_map(|e| match e {
                    Event::Text(t) | Event::Code(t) => Some(t.as_ref()),
                    _ => None,
                })
                .collect();
            (target, vec![Event::Text(dest_url)])
        } else {
            (dest_url.to_string(), inner)
        };
        link.extend(text);
        link.push_back(Event::End(TagEnd::Link));
        let href = wiki_href(wiki_url, target.trim());
        Some(Event::Start(Tag::Link { link_type: LinkType::Inline, dest_url: href.into(), title, id }))
    })
}

/// Makes links of web addresses, and in the texts of a repository also of
/// `#12` and `@name` (see [`linkify`]), but not in code and links.
fn with_addresses<'a>(src: &'a str, events: impl Iterator<Item = (Event<'a>, Range<usize>)>, repo: &str) -> impl Iterator<Item = Event<'a>> {
    let mut events = TextMergeWithOffset::new(events);
    // Those that were looked at early, and what's to be returned next.
    let (mut ahead, mut out) = (VecDeque::new(), VecDeque::new());
    // How many elements the text is in in which it's left alone: made with
    // Markdown, and written as HTML.
    let (mut inside, mut inside_html) = (0usize, 0usize);
    // Up to where it's known which addresses go on.
    let mut tried = 0;
    std::iter::from_fn(move || {
        loop {
            if let Some(event) = out.pop_front() {
                return Some(event);
            }
            let (event, range) = ahead.pop_front().or_else(|| events.next())?;
            match &event {
                Event::Start(Tag::CodeBlock(_) | Tag::Image { .. } | Tag::Link { .. }) => inside += 1,
                Event::End(TagEnd::CodeBlock | TagEnd::Image | TagEnd::Link) => inside = inside.saturating_sub(1),
                Event::Html(html) | Event::InlineHtml(html) => inside_html = still_open(html, inside_html),
                Event::Text(text) if inside == 0 && inside_html == 0 => {
                    let mut text = Cow::Borrowed(text.as_ref());
                    if range.start >= tried
                        && let Some(end) = goes_on(src, &text, &range)
                    {
                        tried = end;
                        // Not the end of what the text is in, whose range
                        // starts before it.
                        let part = |r: &Range<usize>| range.end <= r.start && r.start < end;
                        while ahead.back().is_none_or(|(_, r)| part(r))
                            && let Some(next) = events.next()
                        {
                            ahead.push_back(next);
                        }
                        let count = ahead.iter().take_while(|(_, r)| part(r)).count();
                        let last = count.checked_sub(1).map_or(0, |i| ahead[i].1.end);
                        let as_written = ahead.iter().take(count).all(|(event, r)| match event {
                            Event::Text(text) => src.get(r.clone()) == Some(text),
                            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => r.end <= end,
                            Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => r.end <= end,
                            _ => false,
                        });
                        if last >= end && as_written {
                            ahead.drain(..count);
                            text = Cow::Owned(format!("{text}{}", &src[range.end..last]));
                        }
                    }
                    linkify(&text, repo, &mut out);
                    continue;
                }
                _ => {}
            }
            return Some(event);
        }
    })
}

/// If `text`, which is what's written at `range`, ends in a web address that
/// goes on where Markdown sees emphasis (`https://example.com/__init__.py`):
/// where it ends.
fn goes_on(src: &str, text: &str, range: &Range<usize>) -> Option<usize> {
    if src.get(range.clone()) != Some(text) || !src[range.end..].starts_with(['*', '_', '~']) {
        return None;
    }
    let word = text.rfind(|c: char| c.is_whitespace() || c == '<').map_or(0, |at| at + 1);
    let word = text.get(word..)?;
    let at = range.end - word.len() + ["http", "HTTP", "www."].iter().filter_map(|start| word.find(start)).min()?;
    let end = at + web_address(&src[at..])?;
    (end > range.end).then_some(end)
}

/// How many elements whose text is left alone are open after `html`, if
/// there were `open` before it.
fn still_open(html: &str, mut open: usize) -> usize {
    for tag in html.split('<').skip(1) {
        let (closing, tag) = tag.strip_prefix('/').map_or((false, tag), |tag| (true, tag));
        let name = &tag[..tag.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(tag.len())];
        let is_link = name.eq_ignore_ascii_case("a") && (closing || tag.to_ascii_lowercase().contains("href"));
        if is_link || name.eq_ignore_ascii_case("code") || name.eq_ignore_ascii_case("pre") {
            open = if closing { open.saturating_sub(1) } else { open + 1 };
        }
    }
    open
}

/// The length of the web address that `text` starts with, if it does, by the
/// rules of GitHub's Markdown: up to the next space, but without the
/// punctuation of the sentence it's in.
fn web_address(text: &str) -> Option<usize> {
    let starts = |start: &str| text.get(..start.len()).is_some_and(|t| t.eq_ignore_ascii_case(start));
    let host = match ["https://", "http://", "www."].into_iter().find(|start| starts(start))? {
        "www." => text,
        scheme => &text[scheme.len()..],
    };
    let before = text.len() - host.len();
    let host = &host[..host.find(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '.' | '_'))).unwrap_or(host.len())];
    let named = host.starts_with(char::is_alphanumeric) && !host.rsplit('.').take(2).any(|part| part.contains('_'));
    if !named || (before == 0 && host.trim_end_matches('.').len() <= "www.".len()) {
        return None;
    }
    let ends = |c: char| {
        c.is_whitespace() || c.is_control() || matches!(c, '<' | '，' | '。' | '、' | '；' | '：' | '！' | '？' | '（' | '）' | '「' | '」' | '《' | '》')
    };
    let mut address = &text[..text.find(ends).unwrap_or(text.len())];
    // How many closing brackets there are more than opening ones.
    let count = |c: char| address.matches(c).count();
    let mut unopened = [('(', ')'), ('[', ']'), ('{', '}')].map(|(open, close)| (close, count(close).saturating_sub(count(open))));
    while let Some(last) = address.chars().next_back() {
        let cut = match unopened.iter_mut().find(|(close, _)| *close == last) {
            Some((_, more)) => {
                let cut = *more > 0;
                *more = more.saturating_sub(1);
                cut
            }
            None => matches!(last, '?' | '!' | '.' | ',' | ':' | ';' | '*' | '_' | '~' | '\'' | '"' | '…' | '”' | '’' | '»'),
        };
        if !cut {
            break;
        }
        address = &address[..address.len() - last.len_utf8()];
    }
    (address.len() > before).then_some(address.len())
}

/// Splits text into plain text and links: for web addresses, and for `#12`
/// and `@name` in the texts of the repository at `repo`, if there's one.
fn linkify(text: &str, repo: &str, out: &mut VecDeque<Event<'_>>) {
    let bytes = text.as_bytes();
    let mut plain_start = 0;
    let mut i = 0;
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'&' || b == b'/';
    while i < bytes.len() {
        let rest = &bytes[i + 1..];
        // What's shown as the link, and where that leads.
        let link = match bytes[i] {
            b'h' | b'H' | b'w' | b'W' if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() => {
                let in_name = matches!(bytes[i], b'w' | b'W') && i > 0 && matches!(bytes[i - 1], b'.' | b'-' | b'_' | b'/' | b'@' | b':');
                web_address(&text[i..]).filter(|_| !in_name).map(|len| {
                    let address = &text[i..i + len];
                    (address, if matches!(bytes[i], b'w' | b'W') { format!("http://{address}") } else { address.to_owned() })
                })
            }
            b'#' if !repo.is_empty() && (i == 0 || !word(bytes[i - 1])) => {
                let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
                let ends_cleanly = rest.get(digits).is_none_or(|b| !b.is_ascii_alphanumeric());
                ((1..=9).contains(&digits) && rest[0] != b'0' && ends_cleanly).then(|| {
                    let reference = &text[i..i + 1 + digits];
                    (reference, format!("{repo}/issues/{}", &reference[1..]))
                })
            }
            b'@' if !repo.is_empty() && (i == 0 || !word(bytes[i - 1])) => {
                let len = rest.iter().take_while(|b| b.is_ascii_alphanumeric() || **b == b'-').count().min(39);
                let name = text[i + 1..i + 1 + len].trim_end_matches('-');
                (!name.is_empty() && !name.starts_with('-')).then(|| (&text[i..i + 1 + name.len()], format!("/{name}")))
            }
            _ => None,
        };
        let Some((shown, to)) = link else {
            i += 1;
            continue;
        };
        if plain_start < i {
            out.push_back(Event::Text(text[plain_start..i].to_owned().into()));
        }
        let (title, id) = (CowStr::from(""), CowStr::from(""));
        out.push_back(Event::Start(Tag::Link { link_type: LinkType::Inline, dest_url: to.into(), title, id }));
        out.push_back(Event::Text(shown.to_owned().into()));
        out.push_back(Event::End(TagEnd::Link));
        i += shown.len();
        plain_start = i;
    }
    if plain_start < text.len() {
        out.push_back(Event::Text(text[plain_start..].to_owned().into()));
    }
}

/// The id that GitHub gives a heading: in lower case, without punctuation,
/// and with hyphens for spaces.
fn slug(heading: &str) -> String {
    static PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w\- ]").expect("a valid expression"));
    PUNCTUATION.replace_all(&heading.to_lowercase(), "").replace(' ', "-")
}

/// How much of a heading goes into its id.
const MAX_SLUG: usize = 200;

/// Gives headings ids made of their text, and has the links in `html` that
/// lead to a place in the text (`#install`) lead to its ids, which begin with
/// `prefix`. `html` is what [`clean`] wrote: in one spelling, and complete.
fn with_anchors(html: &str, prefix: &str) -> String {
    if !html.contains("<h") && !html.contains("href=\"#") {
        return html.to_owned();
    }
    // What the author named comes first.
    let mut ids = HashSet::new();
    let mut headings: Vec<(usize, String)> = Vec::new();
    let (mut heading, mut read) = (false, 0);
    for tag in tags(html) {
        if heading && let Some((_, text)) = headings.last_mut() {
            text.push_str(&unescape(&html[read..tag.start]));
        }
        read = tag.end;
        let tag = &html[tag];
        let id = attribute(tag, "id").or_else(|| attribute(tag, "name").filter(|_| tag.starts_with("<a "))).map(|id| unescape(&tag[id]).into_owned());
        let named = id.as_deref().and_then(|id| id.strip_prefix(prefix)).is_some_and(|id| ids.insert(id.to_owned()));
        if is_heading(tag.strip_prefix("</").unwrap_or(tag.trim_start_matches('<'))) {
            heading = !tag.starts_with("</") && !named;
            if heading {
                // The id goes after `<h2`.
                headings.push((read - tag.len() + "<h2".len(), String::new()));
            }
        }
    }
    let mut again: HashMap<String, usize> = HashMap::new();
    let mut new_ids = Vec::new();
    for (at, text) in headings {
        let text: String = text.chars().take(MAX_SLUG).collect();
        let name = slug(&text);
        if name.is_empty() {
            continue;
        }
        let count = again.entry(name.clone()).or_default();
        let mut id = name.clone();
        while !ids.insert(id.clone()) {
            *count += 1;
            id = format!("{name}-{count}");
        }
        new_ids.push((at, format!(" id=\"{prefix}{id}\"")));
    }
    let mut insert = new_ids;
    for tag in tags(html) {
        if html[tag.clone()].starts_with("<a ")
            && let Some(href) = attribute(&html[tag.clone()], "href")
            && let Some(place) = unescape(&html[tag.clone()][href.clone()]).strip_prefix('#')
            && (ids.contains(place) || ids.contains(&*percent_decode_str(place).decode_utf8_lossy()))
        {
            insert.push((tag.start + href.start + 1, prefix.to_owned()));
        }
    }
    insert.sort_by_key(|(at, _)| *at);
    let mut out = String::with_capacity(html.len() + insert.iter().map(|(_, new)| new.len()).sum::<usize>());
    let mut written = 0;
    for (at, new) in insert {
        out.push_str(&html[written..at]);
        out.push_str(&new);
        written = at;
    }
    out.push_str(&html[written..]);
    out
}

fn is_heading(tag: &str) -> bool {
    matches!(tag.as_bytes(), [b'h', b'1'..=b'6', b' ' | b'>', ..])
}

/// Where the tags in cleaned HTML are.
fn tags(html: &str) -> impl Iterator<Item = Range<usize>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at + html[at..].find('<')?;
        let mut quoted = false;
        let len = html[start..].bytes().position(|b| {
            quoted ^= b == b'"';
            b == b'>' && !quoted
        })?;
        at = start + len + 1;
        Some(start..at)
    })
}

/// Where in a tag of cleaned HTML the value of an attribute is.
fn attribute(tag: &str, name: &str) -> Option<Range<usize>> {
    let mut at = 0;
    // `<a href="…" rel="…">`: every other piece is a value.
    let mut pieces = tag.split('"');
    while let (Some(before), Some(value)) = (pieces.next(), pieces.next()) {
        let start = at + before.len() + 1;
        if before.strip_suffix('=').is_some_and(|before| before.rsplit(' ').next() == Some(name)) {
            return Some(start..start + value.len());
        }
        at = start + value.len() + 1;
    }
    None
}

/// Text or the value of an attribute in cleaned HTML, as it's meant.
fn unescape(html: &str) -> Cow<'_, str> {
    if !html.contains('&') {
        return html.into();
    }
    // `&amp;` is the last: `&amp;lt;` means `&lt;`.
    html.replace("&nbsp;", "\u{a0}").replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&").into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in `docs/` of ada/engine.
    fn file() -> Arc<Links> {
        in_folder("docs")
    }

    fn in_folder(dir: &str) -> Arc<Links> {
        let (pages, files) = ("/ada/engine/blob/main".into(), "/ada/engine/raw/main".into());
        Arc::new(Links { kind: Kind::File, pages, files, dir: dir.into(), repo: String::new() })
    }

    /// A comment in ada/engine.
    fn comment() -> Arc<Links> {
        let (pages, files) = ("/ada/engine/blob/main".into(), "/ada/engine/raw/main".into());
        Arc::new(Links { pages, files, repo: "/ada/engine".into(), ..Links::default() })
    }

    fn wiki() -> Arc<Links> {
        Arc::new(Links { kind: Kind::Wiki, pages: "/a/r/wiki".into(), files: "/a/r/wiki/_raw".into(), ..Links::default() })
    }

    fn html(src: &str, links: &Arc<Links>) -> String {
        markdown(src, links, "", 1_000_000).unwrap()
    }

    /// The addresses of links and images, in their order.
    fn addresses(html: &str) -> Vec<String> {
        let address = |tag: &str| attribute(tag, "href").or_else(|| attribute(tag, "src")).map(|at| unescape(&tag[at]).into_owned());
        tags(html).filter_map(|tag| address(&html[tag])).collect()
    }

    /// What would become too long or take too long isn't rendered.
    #[test]
    fn limits() {
        let short = |src: &str, max: usize| markdown(src, &file(), "", max);
        assert_eq!(short("*a*", 21).as_deref(), Some("<p><em>a</em></p>\n"));
        assert_eq!(short("*a*", 17), None);
        let max = 1024 * 1024;
        let refs = |src: &str| markdown(src, &comment(), "", max);
        assert!(refs(&"#1 ".repeat(2_000)).is_some_and(|html| html.matches("<a ").count() == 2_000));
        assert_eq!(refs(&"#1 ".repeat(20_000)), None);
        // An image's address gets longer: it's fetched through the proxy.
        let images = "![](http://a.b/::::::::::::)".repeat(100);
        assert!(short(&images, 20_000).is_some_and(|html| html.len() > 10_000));
        assert_eq!(short(&images, 10_000), None);
        // These are short, but become long, or deep.
        for src in ["<b>\n\n".repeat(10_000), "> ".repeat(30_000), format!("{}\n\n{}", "<b><i><u>".repeat(1_000), "x\n\n".repeat(10_000))] {
            assert_eq!(refs(&src), None, "{}", &src[..20]);
        }
    }

    /// Crafted texts that look like the beginning of something, over and
    /// over, take no longer than others.
    #[test]
    fn crafted_texts_take_no_longer() {
        let max = 8 * 1024 * 1024;
        for src in ["http://a*b*", "http://a_", "www.a__b__(", "[[a|", "http://", "@a#1", "(www.a", "<a href>", "# #\n", "# a\n", "[a](#a)", "&amp;"] {
            let started = crate::render::thread_time();
            markdown(&src.repeat(200_000 / src.len()), &comment(), "", max);
            markdown(&src.repeat(200_000 / src.len()), &wiki(), "", max);
            let took = crate::render::thread_time() - started;
            assert!(took.as_secs() < 20, "{src:?}: {took:?}");
        }
    }

    #[test]
    fn relative_addresses() {
        let links = |src: &str, links: &Arc<Links>| addresses(&html(src, links));
        assert_eq!(
            links("[a](guide.md?plain=1#x) [b](../LICENSE) [c](https://x.org) [d](#top) ![i](img/logo.png)", &file()),
            [
                "/ada/engine/blob/main/docs/guide.md?plain=1#x",
                "/ada/engine/blob/main/LICENSE",
                "https://x.org",
                "#top",
                "/ada/engine/raw/main/docs/img/logo.png"
            ]
        );
        // The same in HTML, where most projects have their logo.
        assert_eq!(
            links("<p align=\"center\"><a href=\"guide.md\"><img src=\"../logo.png\"></a> <img src='/a b.png'></p>", &file()),
            ["/ada/engine/blob/main/docs/guide.md", "/ada/engine/raw/main/logo.png", "/ada/engine/raw/main/a%20b.png"]
        );
        // From the root of the repository, but in other texts of the site.
        assert_eq!(links("[a](/src/a.md) [b](//x.org/y) [c](/)", &file()), ["/ada/engine/blob/main/src/a.md", "//x.org/y", "/ada/engine/blob/main"]);
        assert_eq!(links("[a](/bob/x/issues/3) [b](src/a.rs#L3)", &comment()), ["/bob/x/issues/3", "/ada/engine/blob/main/src/a.rs#L3"]);
        // Above it, the project's pages.
        assert_eq!(links("[Report a bug](../../../issues) [x](../../../../../../../x)", &file()), ["/ada/engine/issues", "/x"]);
        let branch = Links { pages: "/ada/engine/blob/fix/typo".into(), kind: Kind::File, ..Links::default() };
        assert_eq!(links("[x](../../issues) [y](a.md)", &Arc::new(branch)), ["/ada/engine/issues", "/ada/engine/blob/fix/typo/a.md"]);
        // Names of folders are encoded, and what's encoded stays so.
        assert_eq!(links("[x](a%20b.md) [y](ä.md) ![z](z.png)", &in_folder("examples/C#/50%?")), [
            "/ada/engine/blob/main/examples/C%23/50%25%3F/a%20b.md",
            "/ada/engine/blob/main/examples/C%23/50%25%3F/%C3%A4.md",
            "/ada/engine/raw/main/examples/C%23/50%25%3F/z.png"
        ]);
        // Where there's no repository.
        assert_eq!(links("[x](y)", &Arc::default()), ["/y"]);
    }

    /// Links that aren't web addresses stay what they are, if they're known
    /// to be harmless.
    #[test]
    fn other_schemes() {
        let html = html(
            "[call](tel:+491234) [s](sms:+49) [m](MAILTO:a@example.com) <ada@example.com> [x](xmpp:a@example.com)\n\
             [y](javascript:alert(1)) [z](data:text/html,x) [n](notes:a.md) [f](./notes:a.md) <a href=\"java\nscript:alert(1)\">j</a>\n\n\
             <script>alert(1)</script>",
            &file(),
        );
        assert_eq!(
            addresses(&html),
            ["tel:+491234", "sms:+49", "MAILTO:a@example.com", "mailto:ada@example.com", "xmpp:a@example.com", "/ada/engine/blob/main/docs/notes:a.md"]
        );
        assert!(!html.contains("alert(1)\"") && !html.contains("<script"), "{html}");
    }

    #[test]
    fn images() {
        let text = html(
            "![ci](https://ci.example.com/badge.svg) ![local](logo.png)\n\n\
             <img src=\"//tracker.example/pixel.gif\" srcset=\"https://tracker.example/2x.gif 2x\">",
            &in_folder(""),
        );
        assert!(text.contains(r#"src="/_image?url=https%3A%2F%2Fci.example.com%2Fbadge.svg&amp;sig="#), "{text}");
        assert!(text.contains(r#"src="/_image?url=https%3A%2F%2Ftracker.example%2Fpixel.gif&amp;sig="#), "{text}");
        assert!(text.contains(r#"src="/ada/engine/raw/main/logo.png""#));
        assert!(!text.contains("srcset") && !text.contains("\"https://") && !text.contains("\"//"), "{text}");
        // Pages of keel aren't loaded as images: that would mark an issue as
        // read for whoever looks at the text.
        for (src, links) in [
            ("![](/ada/secret/issues/3)", comment()),
            ("<img src=/ada/secret/issues/3>", comment()),
            ("![](../../../issues/3)", file()),
            ("<img src='../../../../../ada/secret/issues/3'>", file()),
            ("<img src='x/../../../../issues/3'>", file()),
            ("<img src='?x'>", wiki()),
            ("![](../issues/3)", wiki()),
        ] {
            let text = html(src, &links);
            assert!(text.contains("<img") && !text.contains("src="), "{text}");
        }
        // What's in the text of an image is only text.
        assert!(html("![see #1](a.png)", &comment()).contains("alt=\"see #1\""));
    }

    #[test]
    fn web_addresses() {
        let to = |src: &str| addresses(&html(src, &comment()));
        for (text, address) in [
            ("https://ci.example.com/build/123", "https://ci.example.com/build/123"),
            ("See HTTP://localhost:3000/a_b_#5, or ask.", "HTTP://localhost:3000/a_b_#5"),
            ("(https://en.example.org/wiki/Rust_(language))", "https://en.example.org/wiki/Rust_(language)"),
            ("Is it https://example.com?", "https://example.com"),
            ("**https://example.com/a?b=1&c=2**", "https://example.com/a?b=1&c=2"),
            ("www.example.com/x;", "http://www.example.com/x"),
            ("请看https://example.com/页面。谢谢", "https://example.com/%E9%A1%B5%E9%9D%A2"),
            // Markdown sees emphasis in these.
            ("https://example.com/src/__init__.py, please", "https://example.com/src/__init__.py"),
            ("https://example.com/_a_/*b*/c d", "https://example.com/_a_/*b*/c"),
            ("*https://example.com/__a__b*", "https://example.com/__a__b"),
            ("~~https://example.com/__a__~~/b", "https://example.com/"),
            ("| a |\n|---|\n| https://example.com |", "https://example.com"),
        ] {
            let text = html(text, &comment());
            assert_eq!(addresses(&text), [address], "{text}");
        }
        assert!(html("https://example.com/src/__init__.py, please", &comment()).contains(">https://example.com/src/__init__.py</a>, please"));
        for text in [
            "`https://example.com`",
            "    https://example.com",
            "https://",
            "https://…",
            "http://<host>/x",
            "https://a_b.c_d",
            "xhttps://example.com",
            "www.",
            "awww.example.com",
            "x@www.example.com",
            "<code>https://example.com</code>",
            "<pre>\n\nhttps://example.com\n\n</pre>",
        ] {
            assert!(to(text).is_empty(), "{text}: {}", html(text, &comment()));
        }
        // A link's text isn't another link.
        assert_eq!(to("[https://example.com](https://example.org)"), ["https://example.org"]);
        assert_eq!(to("<a href=\"https://example.org\">https://example.com</a> https://example.net"), ["https://example.org", "https://example.net"]);
        assert_eq!(to("<a name=\"top\"></a>https://example.net"), ["https://example.net"]);
        // Everywhere.
        assert_eq!(addresses(&html("https://example.com #1 @bob", &file())), ["https://example.com"]);
        assert_eq!(addresses(&html("https://example.com", &wiki())), ["https://example.com"]);
        // Nor does one become more than a link.
        let odd = html("https://example.com/\"onclick=\"alert(1) https://example.com/'x", &comment());
        assert!(odd.contains("href=\"https://example.com/%22onclick=%22alert(1)\""), "{odd}");
    }

    #[test]
    fn issue_references_and_mentions() {
        let text = html("Fixes #12, see @bob-x. Not #0, a#3, x@y.org, `#4`, a_b_#7 or [#5](https://x.org).\n\n```\n#6\n```", &comment());
        assert_eq!(addresses(&text), ["/ada/engine/issues/12", "/bob-x", "https://x.org"], "{text}");
        assert!(text.contains(">#12</a>, see <a href=\"/bob-x\" rel=\"noopener noreferrer\">@bob-x</a>."), "{text}");
        // Only comments have them.
        assert!(!html("#12 @bob", &file()).contains("<a"));
    }

    #[test]
    fn headings() {
        // The ids that GitHub gives them.
        let page = "# Getting Started\n## `cargo` & *friends*: 50% faster!\n## Größe\n## Setup\n## Setup\n## Setup 1\n## 🚀 Launch_it\n## 🎉\n## Own {#own}\n\
                    <h2 align=\"center\">In <b>HTML</b></h2>\n\n<h3 id=\"by-hand\">x</h3>\n<a name=\"old\"></a>\n";
        let text = html(page, &file());
        let ids: Vec<&str> = text.split("id=\"user-content-").skip(1).map(|id| id.split('"').next().unwrap()).collect();
        let want = ["getting-started", "cargo--friends-50-faster", "größe", "setup", "setup-1", "setup-1-1", "-launch_it", "own", "in-html", "by-hand"];
        assert_eq!(ids, want, "{text}");
        assert!(text.contains("<h2 id=\"user-content-in-html\" align=\"center\">") && text.contains("<a name=\"user-content-old\""), "{text}");
        // Links to them, however they're spelled.
        let links = "[a](#getting-started) [b](#größe) [c](#gr%C3%B6%C3%9Fe) [d](#setup-1) [e](#own) [f](#by-hand) [g](#old) <a href=\"#in-html\">h</a>";
        let there = html(&format!("{links}\n\n{page}"), &file());
        let to: Vec<String> = addresses(&there).iter().map(|to| percent_decode_str(to).decode_utf8_lossy().into_owned()).collect();
        assert_eq!(to, ["getting-started", "größe", "größe", "setup-1", "own", "by-hand", "old", "in-html"].map(|id| format!("#user-content-{id}")));
        // Other places are the page's own.
        assert_eq!(addresses(&html("[x](#comment-12) [y](#Setup)\n# Setup", &comment())), ["#comment-12", "#Setup"]);
        // In another file.
        assert_eq!(
            addresses(&html("[a](b.md#first-steps) [b](b.rs#L10) [c](b.md) [d](b.md?plain=1#L3) [e](b.md#user-content-x)", &in_folder(""))),
            ["b.md#user-content-first-steps", "b.rs#L10", "b.md", "b.md?plain=1#L3", "b.md#user-content-x"].map(|to| format!("/ada/engine/blob/main/{to}"))
        );
        // Several texts on one page don't get into each other's way.
        let two = markdown("# A\n[x](#a) [^1]\n\n[^1]: Note.", &comment(), "12.", 10_000).unwrap();
        assert!(two.contains("<h1 id=\"user-content-12.a\">") && two.contains("href=\"#user-content-12.a\""), "{two}");
        assert!(two.contains("href=\"#user-content-12.fn-1\"") && two.contains("id=\"user-content-12.fn-1\""), "{two}");
    }

    #[test]
    fn html_keeps_what_places_it() {
        let text = html("<h1 align=\"center\">x</h1>\n<div align=\"center\" onclick=\"x()\" style=\"color: red\" id=\"readme\">y</div>\n", &file());
        assert!(text.contains("align=\"center\">x</h1>") && !text.contains("onclick") && !text.contains("style"), "{text}");
        // Markdown can't take the page's own ids.
        assert!(text.contains("id=\"user-content-readme\""), "{text}");
        let table = html("| a | b |\n|--:|:-:|\n| 1 | 2 |\n\n`\" style=\"text-align: right\">`", &file());
        assert!(table.contains("<td align=\"right\">1</td><td align=\"center\">2</td>"), "{table}");
        assert!(table.contains("<code>\" style=\"text-align: right\"&gt;</code>"), "{table}");
    }

    #[test]
    fn task_lists_and_footnotes() {
        let html = html("- [x] done\n- [ ] open\n\nText[^1].\n\n[^1]: Note.\n\n<input type=\"text\" name=\"q\">\n", &file());
        // Every `<input>` is a disabled checkbox (attributes in no set order).
        assert_eq!(html.matches("<input ").count(), 3, "{html}");
        assert_eq!(html.matches(r#"type="checkbox""#).count(), 3, "{html}");
        assert_eq!(html.matches(r#"disabled="""#).count(), 3, "{html}");
        assert_eq!(html.matches(r#"checked="""#).count(), 1, "{html}");
        assert!(!html.contains("name=") && !html.contains(r#""text""#), "{html}");
        assert!(html.contains(r##"<a href="#user-content-fn-1""##), "{html}");
        assert!(
            html.contains(r#"<div class="footnote-definition" id="user-content-fn-1"><sup class="footnote-definition-label">1</sup>"#),
            "{html}"
        );
    }

    #[test]
    fn wiki_pages() {
        let page = html(
            "[[Getting Started]] [[the setup|Setup Guide#install]] [x](Other-Page) ![i](img/a.png) [[#top]] [[Setup Guide#Install the tool]] [y](Other-Page#a) [z](../issues)\n# Top",
            &wiki(),
        );
        assert_eq!(
            addresses(&page),
            [
                "/a/r/wiki/Getting-Started",
                "/a/r/wiki/Setup-Guide#user-content-install",
                "/a/r/wiki/Other-Page",
                "/a/r/wiki/_raw/img/a.png",
                "#user-content-top",
                "/a/r/wiki/Setup-Guide#user-content-install-the-tool",
                "/a/r/wiki/Other-Page#user-content-a",
                "/a/r/issues"
            ]
        );
        assert!(page.contains(">Getting Started</a>") && page.contains(">the setup</a>"), "{page}");
        assert!(html("`[[x]]`", &wiki()).contains("<code>[[x]]</code>"));
    }
}
