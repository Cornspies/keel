//! HTML rendering helpers: syntax highlighting, dates and sizes.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;
use std::time::Duration;

use syntect::highlighting::{Color, FontStyle};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};
use syntect::util::LinesWithEndings;
use two_face::theme::EmbeddedThemeName;

/// Files larger than this are shown without highlighting: syntect is the
/// slowest part of rendering a page and huge files are rarely read anyway.
const MAX_HIGHLIGHT_BYTES: usize = 256 * 1024;
/// Lines longer than this (data, minified code) are shown without colours,
/// and the next goes on as if they weren't there. For some grammars the
/// time a line takes grows with the cube of its length: 500 bytes can take
/// a second or two, twice as many ten.
const MAX_HIGHLIGHT_LINE_BYTES: usize = 500;
/// The rest of a file is shown without colours once they've taken this much
/// processor time. Most files take a few hundredths of a second.
const MAX_HIGHLIGHT_TIME: Duration = Duration::from_secs(2);
/// Or once this many syntax scopes are inside each other: what's inside all
/// of them is looked at for the colour of each piece of text. Real code
/// stays far below it.
const MAX_HIGHLIGHT_DEPTH: usize = 400;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// A theme, read the way a browser read the stylesheet keel sent for it
/// until 0.24.2. Code was marked up with a span for every syntax scope,
/// nested, the scope's parts as classes (`string.quoted.double.c` became
/// `<span class="hl-string hl-quoted hl-double hl-c">`), and the theme was
/// a stylesheet over those classes (`.hl-string { color: … }`). That made
/// a page about 25 times the size of the file it showed.
///
/// Now the same rules are applied here, and only their outcome is sent:
/// a span where the colour changes (see [`Look`]). The outcome is the
/// same for every character, which is why this follows CSS and not the
/// theme format's own (slightly different) rules for which rule wins.
struct Sheet {
    selectors: Vec<Selector>,
    /// For each of the theme's rules: the class of its colour (its place
    /// in `colors`), if it sets one, and its font style.
    rules: Vec<(Option<u8>, FontStyle)>,
    /// The colours the theme gives code, each a class by its place here.
    colors: Vec<Color>,
}

/// One selector of a rule, as in `.hl-meta.hl-mapping .hl-string`.
struct Selector {
    /// The classes the element must have (last), and those ancestors of
    /// it must have, outermost first.
    path: Vec<Vec<String>>,
    /// How many classes that is: what CSS weighs selectors by.
    classes: usize,
    /// Which rule it belongs to: of two selectors that weigh the same,
    /// the later rule's wins.
    rule: usize,
}

/// The classes the element for `scope` had.
fn classes_of(scope: Scope) -> Vec<String> {
    scope.build_string().split('.').map(str::to_owned).collect()
}

impl Selector {
    /// Whether it matches the innermost of these nested elements, each
    /// given by its classes.
    fn matches(&self, elements: &[Vec<String>]) -> bool {
        let has = |element: &Vec<String>, part: &Vec<String>| part.iter().all(|class| element.contains(class));
        let mut parts = self.path.iter().rev();
        let mut elements = elements.iter().rev();
        match (parts.next(), elements.next()) {
            (Some(part), Some(element)) if has(element, part) => {}
            _ => return false,
        }
        // Each earlier part, some ancestor further out than the last.
        parts.all(|part| elements.any(|element| has(element, part)))
    }
}

impl Sheet {
    fn new(name: EmbeddedThemeName) -> Self {
        let themes = two_face::theme::extra();
        let (mut selectors, mut rules, mut colors) = (Vec::new(), Vec::new(), Vec::new());
        for (rule, item) in themes.get(name).scopes.iter().enumerate() {
            let color = item.style.foreground.map(|color| match colors.iter().position(|c| *c == color) {
                Some(class) => class as u8,
                None => {
                    colors.push(color);
                    (colors.len() - 1) as u8
                }
            });
            rules.push((color, item.style.font_style.unwrap_or_default()));
            for selector in &item.scope.selectors {
                let path: Vec<Vec<String>> = selector.extract_scopes().into_iter().map(classes_of).collect();
                if !path.is_empty() {
                    selectors.push(Selector { classes: path.iter().map(Vec::len).sum(), path, rule });
                }
            }
        }
        Self { selectors, rules, colors }
    }

    /// What the rules say about the innermost of these nested elements
    /// itself (not what it inherits): the colour of the rule that wins
    /// there, if any sets one, and the font styles of all that match
    /// (a rule can only add those).
    fn at(&self, elements: &[Vec<String>]) -> (Option<u8>, FontStyle) {
        let mut winner: Option<&Selector> = None;
        let mut font = FontStyle::empty();
        for selector in self.selectors.iter().filter(|s| s.matches(elements)) {
            let (color, style) = self.rules[selector.rule];
            font.insert(style);
            if color.is_some() && winner.is_none_or(|w| (selector.classes, selector.rule) >= (w.classes, w.rule)) {
                winner = Some(selector);
            }
        }
        (winner.and_then(|w| self.rules[w.rule].0), font)
    }
}

/// The themes code is shown in: on light pages and on dark ones.
static LIGHT: LazyLock<Sheet> = LazyLock::new(|| Sheet::new(EmbeddedThemeName::OneHalfLight));
static DARK: LazyLock<Sheet> = LazyLock::new(|| Sheet::new(EmbeddedThemeName::OneHalfDark));

/// Loads the syntax definitions and themes up front so the first request
/// isn't slow.
pub fn warm_up() {
    LazyLock::force(&SYNTAXES);
    LazyLock::force(&LIGHT);
    LazyLock::force(&DARK);
}

/// How a piece of code looks: its colour's class on light pages and on
/// dark ones (`None`: the page's text colour), and its font style.
///
/// It's marked up with just that: `<span class="hl3 hd3">`, the light
/// theme's colour 3 and the dark theme's.
#[derive(Clone, Copy, Default, PartialEq)]
struct Look {
    light: Option<u8>,
    /// `None` also where only the light theme has a colour: that one then
    /// shows on dark pages too (as it did: its rules aren't limited to
    /// light pages).
    dark: Option<u8>,
    font: FontStyle,
    /// What the dark theme adds to `font`.
    dark_font: FontStyle,
}

impl Look {
    /// The look of text inside these nested elements (syntax scopes),
    /// each given by its classes.
    fn of(elements: &[Vec<String>]) -> Self {
        let mut look = Self::default();
        let (mut light_set, mut dark_set) = (false, false);
        // From the innermost out: an element a rule colours hides what
        // those around it would pass on; font styles add up.
        for depth in (1..=elements.len()).rev() {
            let (light, font) = LIGHT.at(&elements[..depth]);
            let (dark, dark_font) = DARK.at(&elements[..depth]);
            look.font.insert(font);
            look.dark_font.insert(dark_font);
            if !light_set && light.is_some() {
                (look.light, light_set) = (light, true);
            }
            if !dark_set && (dark.is_some() || light.is_some()) {
                (look.dark, dark_set) = (dark, true);
            }
        }
        look.dark_font.remove(look.font);
        look
    }

    fn plain(self) -> bool {
        self == Self::default()
    }

    /// Appends the classes, separated by spaces.
    fn classes(self, out: &mut String) {
        use std::fmt::Write;
        let mut class = |name: std::fmt::Arguments<'_>| {
            if !out.ends_with('"') {
                out.push(' ');
            }
            let _ = out.write_fmt(name);
        };
        if let Some(n) = self.light {
            class(format_args!("hl{n}"));
        }
        for (font, letter) in FONTS {
            if self.font.contains(font) {
                class(format_args!("hl{letter}"));
            }
        }
        if let Some(n) = self.dark {
            class(format_args!("hd{n}"));
        }
        for (font, letter) in FONTS {
            if self.dark_font.contains(font) {
                class(format_args!("hd{letter}"));
            }
        }
    }
}

/// Font styles, the letter in their classes (`hlb`, `hdi`) and their CSS.
const FONTS: [(FontStyle, char); 3] = [(FontStyle::BOLD, 'b'), (FontStyle::ITALIC, 'i'), (FontStyle::UNDERLINE, 'u')];
const FONT_CSS: [(char, &str); 3] = [('b', "font-weight: bold"), ('i', "font-style: italic"), ('u', "text-decoration: underline")];

/// One Half Light is pale, its comments most of all: the same hues, but dark
/// enough to be read, also on the tints of changed lines. What's invalid is
/// white there, on a red that keel doesn't send.
const LIGHT_TUNED: [(&str, &str); 10] = [
    ("#a0a1a7", "#6b6c74"),
    ("#e45649", "#cf2e1f"),
    ("#0184bc", "#0174a6"),
    ("#c18401", "#926401"),
    ("#50a14f", "#3d7a3c"),
    ("#98c379", "#517735"),
    ("#e06c75", "#ce2b38"),
    ("#e5c07b", "#8e661c"),
    ("#0997b3", "#07778d"),
    ("#fafafa", "#ce2b38"),
];
/// One Half Dark, tuned to the dark theme's indigo: cooler keywords,
/// functions and comments (which are lighter too), a softer orange for
/// numbers.
const DARK_TUNED: [(&str, &str); 4] = [("#c678dd", "#c39bf0"), ("#61afef", "#7fa8ff"), ("#d19a66", "#e0a46e"), ("#5c6370", "#838aa3")];

fn tuned(color: Color, changes: &[(&str, &str)]) -> String {
    let color = hex(color);
    changes.iter().find(|(from, _)| *from == color).map_or(color, |(_, to)| (*to).to_owned())
}

fn hex(c: Color) -> String {
    if c.a == 0xff { format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b) } else { format!("#{:02x}{:02x}{:02x}{:02x}", c.r, c.g, c.b, c.a) }
}

/// CSS for highlighted code (see [`Look`]), following the OS light/dark
/// preference unless the page picks one (`data-theme`, like the site's
/// colors). Only token colours: backgrounds come from the site theme.
pub fn highlight_css() -> String {
    let mut light = String::new();
    for (n, color) in LIGHT.colors.iter().enumerate() {
        light.push_str(&format!(".hl{n} {{ color: {}; }}\n", tuned(*color, &LIGHT_TUNED)));
    }
    for (letter, style) in FONT_CSS {
        light.push_str(&format!(".hl{letter} {{ {style}; }}\n"));
    }
    let mut dark: Vec<(String, String)> = Vec::new();
    for (n, color) in DARK.colors.iter().enumerate() {
        dark.push((format!(".hd{n}"), format!("color: {}", tuned(*color, &DARK_TUNED))));
    }
    for (letter, style) in FONT_CSS {
        dark.push((format!(".hd{letter}"), style.to_owned()));
    }
    // With the scope in front these weigh more than the light theme's
    // classes, which a span on a dark page has as well.
    let scoped = |scope: &str| dark.iter().map(|(class, style)| format!("{scope} {class} {{ {style}; }}\n")).collect::<String>();
    format!(
        "{light}@media (prefers-color-scheme: dark) {{\n{}}}\n{}",
        scoped(":root:not([data-theme=\"light\"])"),
        scoped(":root[data-theme=\"dark\"]")
    )
}

/// The processor time this thread has used: unlike the time that passes, it
/// doesn't depend on what else the server is doing.
#[cfg(unix)]
pub(crate) fn thread_time() -> Duration {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: it only writes to `time`, which it's given to fill in.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

#[cfg(not(unix))]
pub(crate) fn thread_time() -> Duration {
    static START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    START.elapsed()
}

/// Highlights `text` and returns one self-contained HTML fragment per line,
/// so lines can be put in table rows with line numbers. Colours stop where
/// they'd take too long.
pub fn highlight_lines(filename: &str, text: &str) -> Vec<String> {
    highlight_for(filename, text, MAX_HIGHLIGHT_TIME)
}

fn highlight_for(filename: &str, text: &str, max: Duration) -> Vec<String> {
    if text.len() > MAX_HIGHLIGHT_BYTES {
        return plain_lines(text);
    }
    let ss = &*SYNTAXES;
    let ext = filename.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let syntax = ss
        .find_syntax_by_extension(filename)
        .or_else(|| ss.find_syntax_by_extension(ext))
        .or_else(|| ss.find_syntax_by_first_line(text.lines().next().unwrap_or("")));
    let Some(syntax) = syntax else {
        return plain_lines(text);
    };
    let mut parser = ParseState::new(syntax);
    // The syntax scopes the text at hand is in, outermost first.
    let mut scopes = ScopeStack::new();
    // A file has a few hundred different stacks of them, and thousands of
    // pieces of text: the look of each stack is worked out once.
    let mut looks: HashMap<Vec<Scope>, Look> = HashMap::new();
    let mut lines = Vec::new();
    let started = thread_time();
    let mut enough = false;
    for line in LinesWithEndings::from(text) {
        // The line ending isn't shown.
        let shown = line.strip_suffix('\n').unwrap_or(line);
        let shown = shown.strip_suffix('\r').unwrap_or(shown).len();
        enough = enough || scopes.len() > MAX_HIGHLIGHT_DEPTH || thread_time() - started > max;
        if enough || shown > MAX_HIGHLIGHT_LINE_BYTES {
            lines.push(code(&line[..shown]));
            continue;
        }
        let Ok(changes) = parser.parse_line(line, ss) else {
            return plain_lines(text);
        };
        let mut html = String::with_capacity(line.len() * 2);
        let (mut at, mut open) = (0, Look::default());
        // The text up to each change of scopes, then the rest of the line.
        for (end, change) in changes.iter().map(|(end, change)| (*end, Some(change))).chain([(line.len(), None)]) {
            let range = at.min(shown)..end.min(shown);
            let piece = &line[range.clone()];
            at = end;
            // Blank text looks the same in any colour: no reason to end
            // a span for it.
            if !piece.trim().is_empty() {
                let look = match looks.get(scopes.as_slice()) {
                    Some(look) => *look,
                    None if scopes.len() > MAX_HIGHLIGHT_DEPTH => Look::default(),
                    None => {
                        let elements: Vec<Vec<String>> = scopes.as_slice().iter().copied().map(classes_of).collect();
                        let look = Look::of(&elements);
                        looks.insert(scopes.as_slice().to_vec(), look);
                        look
                    }
                };
                if look != open {
                    if !open.plain() {
                        html.push_str("</span>");
                    }
                    if !look.plain() {
                        html.push_str("<span class=\"");
                        look.classes(&mut html);
                        html.push_str("\">");
                    }
                    open = look;
                }
            }
            code_into(&mut html, &line[..shown], range);
            if let Some(change) = change
                && scopes.apply(change).is_err()
            {
                return plain_lines(text);
            }
        }
        if !open.plain() {
            html.push_str("</span>");
        }
        lines.push(html);
    }
    lines
}

pub fn plain_lines(text: &str) -> Vec<String> {
    text.lines().map(code).collect()
}

/// Characters that can't be seen, or that change the direction of the text
/// around them. With them code can do something else than it seems to: a
/// check can be a comment in fact, and a program be in what looks like an
/// empty text. These are Unicode's `Default_Ignorable_Code_Point`, control
/// characters, and those that end a line in some languages.
fn is_hidden(c: char) -> bool {
    matches!(c,
        '\0'..='\x08' | '\n'..='\x1f' | '\x7f'..='\u{9f}'
        | '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}'
        | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}'
        | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
        | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

/// Whether a hidden character is an ordinary part of the text it's in: what
/// joins emoji and the letters of some scripts, and what says how the
/// character before it looks. (A row of those can carry anything.)
fn is_ordinary(c: char, before: Option<char>, after: Option<char>) -> bool {
    let seen = |c: Option<char>| c.is_some_and(|c| !c.is_ascii() && !c.is_whitespace() && !is_hidden(c));
    match c {
        '\u{200c}' | '\u{200d}' => (seen(before) || before == Some('\u{fe0f}')) && seen(after),
        '\u{180b}'..='\u{180d}' | '\u{180f}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}' => {
            seen(before) || after == Some('\u{20e3}') && matches!(before, Some('0'..='9' | '#' | '*'))
        }
        // Files can begin with it.
        '\u{feff}' => before.is_none(),
        _ => false,
    }
}

/// The parts of `text[range]`, in order: `None` for text as it's seen, and
/// for hidden characters in a row what to call them.
fn parts(text: &str, range: Range<usize>) -> impl Iterator<Item = (&str, Option<String>)> {
    let mut at = range.start;
    std::iter::from_fn(move || {
        if at >= range.end {
            return None;
        }
        let mut before = text[..at].chars().next_back();
        let mut chars = text[at..range.end].char_indices().map(|(n, c)| (at + n, c)).peekable();
        let mut next = || {
            let (start, c) = chars.next()?;
            let after = chars.peek().map(|(_, c)| *c).or_else(|| text[start + c.len_utf8()..].chars().next());
            let hidden = is_hidden(c) && !is_ordinary(c, before, after);
            before = Some(c);
            Some((start, c, hidden))
        };
        let (start, first, hidden) = next()?;
        let (mut count, mut end) = (1, range.end);
        while let Some((start, _, same)) = next() {
            if same != hidden {
                end = start;
                break;
            }
            count += 1;
        }
        at = end;
        let name = hidden.then(|| match count {
            1 => format!("U+{:04X}", first as u32),
            n => format!("U+{:04X} and {} more", first as u32, n - 1),
        });
        Some((&text[start..end], name))
    })
}

/// A line of code, as HTML. Hidden characters are still in it, so that
/// copying it works, but the stylesheet shows their names, and they have
/// no effect on the rest.
pub fn code(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + line.len() / 8);
    code_into(&mut out, line, 0..line.len());
    out
}

/// The part `range` of a line.
pub(crate) fn code_into(out: &mut String, line: &str, range: Range<usize>) {
    if line[range.clone()].bytes().all(|b| matches!(b, b'\t' | b' '..=b'~')) {
        return escape_into(out, &line[range]);
    }
    for (part, name) in parts(line, range) {
        match name {
            None => escape_into(out, part),
            Some(name) => {
                out.push_str("<i data-c=\"");
                out.push_str(&name);
                out.push_str("\">");
                // (As it is, a browser would make a line break of it.)
                out.push_str(&part.replace('\r', "&#13;"));
                out.push_str("</i>");
            }
        }
    }
}

/// A file's name, with the names of hidden characters in it:
/// `notes_[U+202E]txt.sh` would look like `notes_hs.txt`.
pub fn file_name(name: &str) -> Cow<'_, str> {
    if !name.chars().any(is_hidden) {
        return Cow::Borrowed(name);
    }
    let shown = parts(name, 0..name.len()).map(|(part, hidden)| match hidden {
        None => Cow::Borrowed(part),
        Some(hidden) => Cow::Owned(format!("[{hidden}]")),
    });
    Cow::Owned(shown.collect())
}

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    escape_into(&mut out, s);
    out
}

fn escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
}

/// Text as it was written, for when it can't be shown with its formatting;
/// `why` says so.
pub fn as_written(src: &str, why: &str) -> String {
    format!("<p class=\"muted\"><em>{}</em></p>\n<pre class=\"plain-doc\">{}</pre>", escape(why), escape(src))
}

/// "3 hours ago", "yesterday", "on 2024-03-01".
pub fn relative_time(ts: i64) -> String {
    let delta = crate::now().saturating_sub(ts);
    let plural = |n: i64, unit: &str| {
        if n == 1 {
            format!("1 {unit} ago")
        } else {
            format!("{n} {unit}s ago")
        }
    };
    match delta {
        d if d < 45 => "just now".into(),
        d if d < 3600 => plural((d + 30) / 60, "minute"),
        d if d < 86400 => plural(d / 3600, "hour"),
        d if d < 2 * 86400 => "yesterday".into(),
        d if d < 30 * 86400 => plural(d / 86400, "day"),
        _ => format!("on {}", date(ts)),
    }
}

/// "in 3 hours", "in a moment".
pub fn time_until(ts: i64) -> String {
    let plural = |n: i64, unit: &str| if n == 1 { format!("in 1 {unit}") } else { format!("in {n} {unit}s") };
    match ts - crate::now() {
        d if d < 60 => "in a moment".into(),
        d if d < 3600 => plural(d / 60, "minute"),
        d => plural(d / 3600, "hour"),
    }
}

/// A number for people: `13,791`. (Templates have it as a reference.)
pub fn number(n: impl std::borrow::Borrow<usize>) -> String {
    let digits = n.borrow().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub fn date(ts: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(ts)
        .ok()
        .and_then(|t| t.format(time::macros::format_description!("[year]-[month]-[day]")).ok())
        .unwrap_or_default()
}

pub fn datetime(ts: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(ts)
        .ok()
        .and_then(|t| {
            t.format(time::macros::format_description!(
                "[year]-[month]-[day] [hour]:[minute] UTC"
            ))
            .ok()
        })
        .unwrap_or_default()
}

pub fn human_size(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_css_follows_the_theme_switch() {
        let css = highlight_css();
        assert!(css.contains(":root[data-theme=\"dark\"] .hd0 { color: #"), "{css}");
        assert!(css.contains("@media (prefers-color-scheme: dark) {\n:root:not([data-theme=\"light\"]) .hd0 { color: #"), "{css}");
        // The dark theme's code colours are tuned to its indigo.
        let dark = &css[css.find("@media").unwrap()..];
        assert!(dark.contains("#c39bf0") && !dark.contains("#c678dd"), "{dark}");
        assert!(css.contains(".hl0 { color: #") && css.contains("#a626a4"), "light keeps One Half Light");
        // A class for every colour either theme uses, and no others.
        assert_eq!(css.matches("\n.hl").count() + 1, LIGHT.colors.len() + 3);
        assert!(LIGHT.colors.len() > 5 && DARK.colors.len() > 5);
    }

    /// Code can be read, on the page and on the tints of changed lines: the
    /// usual measure is a contrast of 4.5 to 1.
    #[test]
    fn code_has_enough_contrast() {
        fn luminance(color: &str) -> f64 {
            let part = |at: usize| {
                let v = f64::from(u8::from_str_radix(&color[at..at + 2], 16).unwrap()) / 255.0;
                if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * part(1) + 0.7152 * part(3) + 0.0722 * part(5)
        }
        let contrast = |a: &str, b: &str| {
            let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
            a.max(b) / a.min(b)
        };
        let css = highlight_css();
        for (theme, class, grounds) in [
            ("light", ".hl", ["#ffffff", "#e6ffec", "#ffebe9"]),
            // The tints as they are on the dark page.
            ("dark", ":root[data-theme=\"dark\"] .hd", ["#10131c", "#152822", "#331d23"]),
        ] {
            let colors: Vec<&str> = css.lines().filter(|l| l.starts_with(class)).filter_map(|l| Some(&l.split_once("color: ")?.1[..7])).collect();
            assert!(colors.len() > 5, "{colors:?}");
            for color in colors {
                for ground in grounds {
                    assert!(contrast(color, ground) >= 4.5, "{theme}: {color} on {ground}: {:.2}", contrast(color, ground));
                }
            }
        }
    }

    #[test]
    fn colours_follow_the_stylesheet_rules() {
        let stack = |scopes: &[&str]| -> Vec<Vec<String>> { scopes.iter().map(|s| s.split('.').map(str::to_owned).collect()).collect() };
        let color = |sheet: &Sheet, scopes: &[&str]| -> Option<String> {
            let elements = stack(scopes);
            (1..=elements.len()).rev().find_map(|depth| sheet.at(&elements[..depth]).0).map(|class| hex(sheet.colors[class as usize]))
        };
        // A rule for the element itself; nothing for scopes no rule names.
        assert_eq!(color(&LIGHT, &["source.c", "comment.block.c"]).as_deref(), Some("#a0a1a7"));
        assert_eq!(color(&LIGHT, &["source.c", "meta.block.c"]), None);
        // An element without a rule of its own takes the colour of the
        // one around it.
        assert_eq!(color(&LIGHT, &["source.c", "string.quoted.double.c", "punctuation.definition.string.begin.c"]).as_deref(), Some("#50a14f"));
        // The innermost element with a rule decides, whatever is around.
        let inner = color(&LIGHT, &["source.shell", "string.quoted.double.shell", "variable.other.readwrite.shell"]);
        assert_eq!(inner, color(&LIGHT, &["source.shell", "variable.other.readwrite.shell"]));
        assert_ne!(inner.as_deref(), Some("#50a14f"), "not the string's");
        // Classes match in any order and however many more there are, as
        // in CSS: `.hl-entity.hl-name` on `entity.other.inherited-class.name`.
        let dark = Look::of(&stack(&["source.c", "meta.preprocessor.macro.c", "entity.name.constant.preprocessor.c"]));
        assert!(dark.dark.is_some(), "the dark theme colours every entity.name");
        // The look says where the themes differ.
        assert!(Look::of(&stack(&["source.c", "meta.block.c"])).plain());
    }

    /// The marks, and the text between them.
    fn marked(html: &str) -> Vec<String> {
        html.split("<i data-c=\"").flat_map(|part| part.split("</i>")).map(|part| part.split("\">").next().unwrap().to_owned()).filter(|part| !part.is_empty()).collect()
    }

    #[test]
    fn hidden_characters_are_named() {
        // A check that is a comment in fact.
        let line = "/* admins only \u{202e} }\u{2066}if (isAdmin)\u{2069} \u{2066} begin */";
        let html = code(line);
        assert_eq!(marked(&html), ["/* admins only ", "U+202E", " }", "U+2066", "if (isAdmin)", "U+2069", " ", "U+2066", " begin */"]);
        // Everything is still there.
        let text = regex::Regex::new("<[^>]*>").unwrap().replace_all(&html, "").into_owned();
        assert_eq!(text, line);
        assert_eq!(code("if (a\u{200b}b) <x>\r"), "if (a<i data-c=\"U+200B\">\u{200b}</i>b) &lt;x&gt;<i data-c=\"U+000D\">&#13;</i>");
        for hidden in ['\u{3164}', '\u{ffa0}', '\u{ad}', '\u{2028}', '\u{85}', '\x1b', '\u{200d}', '\u{feff}', '\u{e0041}', '\u{fe0f}', '\u{180e}'] {
            assert_eq!(marked(&code(&format!("a{hidden}b"))), ["a".to_owned(), format!("U+{:04X}", hidden as u32), "b".to_owned()], "{hidden:?}");
        }
        // Many in a row, as programs are hidden in, have one name.
        let row: String = (0..300u32).map(|n| char::from_u32(0xe0100 + n % 240).unwrap()).collect();
        let html = code(&format!("eval(\"é{row}\")"));
        assert_eq!(marked(&html), ["eval(&quot;é\u{e0100}", "U+E0101 and 298 more", "&quot;)"]);
        assert!(html.contains(&row['\u{e0100}'.len_utf8()..]));

        // What ordinary text has isn't named, nor anything that is seen.
        for text in ["\tlet x = \"ü\";", "❤️ 👩‍💻 🏳️‍🌈 1️⃣ #️⃣ ☺︎", "می\u{200c}خواهم", "葛\u{e0100}城", "a\u{a0}b　c", "עברית العربية", "\u{feff}using System;", ""] {
            assert_eq!(code(text), escape(text));
        }

        // The colours don't get in the way of it.
        let lines = highlight_lines("a.js", "let a = \"👩‍💻❤️\"; // \u{202e}b\u{fe01}\n\tx\u{3164} = 1\n");
        let names = |line: &str| marked(line).into_iter().filter(|part| part.starts_with("U+")).collect::<Vec<_>>();
        assert_eq!((names(&lines[0]), names(&lines[1])), (vec!["U+202E".to_owned(), "U+FE01".to_owned()], vec!["U+3164".to_owned()]));
        assert_eq!(names(&highlight_lines("a.js", &format!("{}\u{202e}", "x".repeat(MAX_HIGHLIGHT_LINE_BYTES)))[0]), ["U+202E"]);
        assert_eq!(names(&plain_lines("a\nb\u{200b}c")[1]), ["U+200B"]);
    }

    #[test]
    fn file_names_show_hidden_characters() {
        assert_eq!(file_name("notes_\u{202e}txt.sh"), "notes_[U+202E]txt.sh");
        assert_eq!(file_name("a\nb\u{200b}\u{200b}"), "a[U+000A]b[U+200B and 1 more]");
        for name in ["main.rs", "größe.txt", "❤️.md", "ملف.txt"] {
            assert!(matches!(file_name(name), Cow::Borrowed(shown) if shown == name) || file_name(name) == name);
        }
    }

    #[test]
    fn highlighted_lines_are_balanced() {
        let src = "/* a\n multi-line comment */\nfn main() {\r\n    let s = \"<b>\";\n}\n";
        let lines = highlight_lines("main.rs", src);
        assert_eq!(lines.len(), 5);
        for l in &lines {
            assert_eq!(l.matches("<span").count(), l.matches("</span>").count(), "{l}");
            assert!(!l.contains('\n') && !l.contains('\r'), "{l:?}");
        }
        // A comment that spans lines is one span on each, in the same
        // colour, and nothing else.
        let comment = lines[0].split_once('>').unwrap().0;
        assert!(comment.starts_with("<span class=\"hl") && comment.contains(" hd"), "{comment}");
        assert_eq!(lines[0], format!("{comment}>/* a</span>"));
        assert_eq!(lines[1], format!("{comment}> multi-line comment */</span>"));
        assert!(lines[3].contains("&lt;b&gt;"));
        assert!(!lines.concat().contains("<b>"));
        // Only classes the stylesheet has.
        let css = highlight_css();
        for class in lines.concat().split('"').filter(|c| c.starts_with("hl") || c.starts_with("hd")).flat_map(|c| c.split(' ')) {
            assert!(css.contains(&format!(".{class} {{")), "{class}");
        }
        // The text is all there, in order.
        let text: String = lines.iter().map(|l| {
            let mut out = String::new();
            let mut in_tag = false;
            for c in l.chars() {
                match c {
                    '<' => in_tag = true,
                    '>' => in_tag = false,
                    c if !in_tag => out.push(c),
                    _ => {}
                }
            }
            out + "\n"
        }).collect();
        assert_eq!(text, "/* a\n multi-line comment */\nfn main() {\n    let s = &quot;&lt;b&gt;&quot;;\n}\n");
    }

    #[test]
    fn highlighting_is_compact() {
        // Much smaller than a span for every syntax scope, which took
        // about 650 bytes for a line like these.
        let src = "static int count(const char *s)\n{\n\tint n = 0;\n\twhile (*s++)\n\t\tn++;\n\treturn n;\n}\n".repeat(50);
        let lines = highlight_lines("count.c", &src);
        assert_eq!(lines.len(), 350);
        let html: usize = lines.iter().map(String::len).sum();
        assert!(html < src.len() * 6, "{html} bytes for {} of code: {}", src.len(), lines[..7].join("\n"));
        assert!(lines[2].contains("<span class=\"hl"), "{}", lines[2]);
    }

    #[test]
    fn unknown_and_huge_files_are_escaped() {
        assert_eq!(highlight_lines("x.unknownext", "<a>\nb"), ["&lt;a&gt;", "b"]);
        let big = "x\n".repeat(MAX_HIGHLIGHT_BYTES);
        assert_eq!(highlight_lines("a.rs", &big).len(), MAX_HIGHLIGHT_BYTES);
        let long_line = format!("let x = \"{}\";\n", "a".repeat(MAX_HIGHLIGHT_LINE_BYTES));
        assert_eq!(highlight_lines("a.rs", &long_line), vec![long_line.trim_end().replace('"', "&quot;")]);
    }

    /// What takes long to highlight is shown without colours.
    #[test]
    fn slow_code_is_plain() {
        // A long line; those after it go on where the one before it ended.
        let long = "x".repeat(MAX_HIGHLIGHT_LINE_BYTES + 1);
        let lines = highlight_lines("a.c", &format!("/* a\n{long}\nb */\nint c;\n"));
        assert_eq!(lines[1], long);
        assert!(lines[2].starts_with("<span") && lines[2].contains(">b */<") && lines[3].contains("<span"), "{lines:?}");
        // The rest of a file for which there's no time left.
        let src = "int a = 1; // <\n".repeat(1000);
        let plain = highlight_for("a.c", &src, Duration::ZERO);
        assert_eq!((plain.len(), plain[999].as_str()), (1000, "int a = 1; // &lt;"));
        // Something in something in something.
        let deep = "(".repeat(400) + "\n";
        let lines = highlight_lines("a.js", &deep.repeat(50));
        assert_eq!((lines.len(), lines[49].as_str()), (50, deep.trim_end()));
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(10), "10 bytes");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MiB");
    }
}
