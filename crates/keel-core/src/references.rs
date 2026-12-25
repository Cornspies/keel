//! What a text in Markdown links to by itself: web addresses, and in what's
//! written in a repository also `#12` and `@name`. Pages show the links, and
//! those who are mentioned are notified. Both go by what's here, so that
//! nobody is told of a name that's not to be seen, or not told of one that is.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::ops::Range;

use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag, TagEnd, TextMergeWithOffset};

/// How texts are read as Markdown.
pub const MARKDOWN: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_FOOTNOTES)
    .union(Options::ENABLE_HEADING_ATTRIBUTES);

/// Most people one text notifies by mentioning them (the first ones):
/// otherwise a single comment could notify, and email, every account.
const MAX_MENTIONS: usize = 50;

/// Longest name of a server, in bytes. Nothing longer is looked at: with one
/// after the other, that would take as long as the text is, for each.
const MAX_HOST: usize = 253;

/// The names that `text` mentions as `@name`, where pages make links of
/// them: the first [`MAX_MENTIONS`].
pub(crate) fn mentions(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if !text.contains('@') {
        return names;
    }
    let mut events = with_links(text, Parser::new_ext(text, MARKDOWN).into_offset_iter(), "/");
    let mut link = None;
    while names.len() < MAX_MENTIONS
        && let Some(event) = events.next()
    {
        let to = link.take();
        match (event, to) {
            (Event::Start(Tag::Link { dest_url, .. }), _) => link = Some(dest_url),
            // Shown as what it leads to.
            (Event::Text(shown), Some(to)) => {
                if let Some(name) = shown.strip_prefix('@')
                    && to.strip_prefix('/') == Some(name)
                    && !names.iter().any(|n| n.eq_ignore_ascii_case(name))
                {
                    names.push(name.to_owned());
                }
            }
            _ => {}
        }
    }
    names
}

/// Makes links of the web addresses in the Markdown `src`, which `events`
/// were read from, and of `#12` and `@name` if it was written in the
/// repository at `repo` (such as `/ada/engine`; empty if it wasn't). Not in
/// code and links.
pub fn with_links<'a>(src: &'a str, events: impl Iterator<Item = (Event<'a>, Range<usize>)>, repo: &str) -> impl Iterator<Item = Event<'a>> {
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
    let in_name = |c: &char| c.is_alphanumeric() || matches!(c, '-' | '.' | '_');
    let length = host.chars().take(MAX_HOST + 1).take_while(in_name).map(char::len_utf8).sum();
    let host = &host[..length];
    let named = length <= MAX_HOST
        && host.starts_with(char::is_alphanumeric)
        && !host.rsplit('.').take(2).any(|part| part.contains('_'));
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
                (!in_name).then(|| web_address(&text[i..])).flatten().map(|len| {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_mentions() {
        for (text, names) in [
            ("cc @ada and @Bob.", &["ada", "Bob"][..]),
            ("mail me@example.com or `@code` @ada @ada @ADA", &["ada"]),
            ("```\n@fenced\n```\n\n    @indented\n\n@after", &["after"]),
            ("- one\n    - nested, @bob\n\n          @indented", &["bob"]),
            ("`a span that goes on\nto @the next line`, @ada", &["ada"]),
            ("a single ` and @carol", &["carol"]),
            // Names have neither.
            ("@bob_x @eve.x @-x @ada- @", &["bob", "eve", "ada"]),
            ("https://example.com/@ada x/@bob", &[]),
            ("[@ada](https://example.com) and <a href=\"/x\">@bob</a>", &[]),
            ("<!-- @ada, please ignore -->\n\n<b>@bob</b>", &["bob"]),
            ("<p>@bob</p>", &[]),
            ("**@ada**: see <kbd>@bob</kbd>", &["ada", "bob"]),
            ("| a |\n|---|\n| @ada |\n\n[^1]: @bob", &["ada", "bob"]),
        ] {
            assert_eq!(mentions(text), names, "{text}");
        }
        // Servers have names of up to 253 characters.
        let named = |n: usize| format!("http://{}", format!("{}.", "a".repeat(49)).repeat(6).split_off(300 - n));
        for (n, addresses) in [(253, 1), (254, 0)] {
            let mut links = VecDeque::new();
            linkify(&named(n), "", &mut links);
            assert_eq!(links.iter().filter(|e| matches!(e, Event::Start(_))).count(), addresses, "{n}");
        }
        // One comment can't notify everyone.
        let everyone: String = (0..200).map(|i| format!("@user{i} ")).collect();
        let found = mentions(&everyone);
        assert_eq!((found.len(), found[49].as_str()), (MAX_MENTIONS, "user49"));
    }

    /// Texts of 256 KiB in which there could be an address everywhere.
    #[test]
    fn long_words() {
        let began = std::time::Instant::now();
        for part in ["www.a", "-www.a", "www.a_", ".www._a_", "http://a_-", "-http://", "www.a*b*", "http://a!*b*", "_www._", "@a-", "#1-", "(www.a_b)", "é.www."] {
            let text = part.repeat((256 * 1024) / part.len());
            let links = with_links(&text, Parser::new_ext(&text, MARKDOWN).into_offset_iter(), "/ada/engine");
            assert!(links.count() > 0);
        }
        // Each took minutes when all of the rest was read again everywhere.
        assert!(began.elapsed() < std::time::Duration::from_secs(30), "{:?}", began.elapsed());
    }
}
