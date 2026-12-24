//! How much work a piece of HTML is, found out before the sanitizer does it.
//!
//! A little HTML can become a lot: a formatting tag that's never closed is
//! opened again in every paragraph after it, with all its attributes, so a
//! page of 64 KiB can turn into hundreds of megabytes. The sanitizer (ammonia)
//! builds the whole document in memory and has no limits. So the same parser
//! goes through the HTML first, and only counts what it would build.

use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{Attribute, QualName, local_name, ns};

use crate::render::thread_time;

/// Elements, attributes and pieces of text. An ordinary file of 1 MiB has
/// about 270,000 of them, and each takes about 250 bytes of memory.
const MAX_PARTS: usize = 300_000;
/// Elements inside each other.
const MAX_DEPTH: usize = 100;
/// Bytes looked at again while the outcome is written (see [`Seen::escape`]).
/// That's quick, a tenth of a second for these.
const MAX_LOOKED_AT_AGAIN: u64 = 4_000_000_000;
/// Processor time. Ordinary HTML of 2 MiB takes a tenth of that.
const MAX_TIME: Duration = Duration::from_secs(1);
/// How much is parsed between looks at the count.
const STEP: usize = 256;

#[derive(Default)]
struct Seen {
    parts: Cell<usize>,
    depth: Cell<usize>,
    /// Of the names and values of attributes.
    attribute_bytes: Cell<usize>,
    looked_at_again: Cell<u64>,
}

impl Seen {
    fn attributes(&self, attrs: &[Attribute]) {
        self.parts.set(self.parts.get() + attrs.len());
        for a in attrs {
            self.attribute_bytes.set(self.attribute_bytes.get() + a.name.local.len() + a.value.len());
            self.escape(&a.value, 0);
        }
    }

    /// Counts what it takes to write out text. For each `&` (and for some
    /// other characters, like `©`) html5ever looks for the next `<` or `>`,
    /// however far away that is, only to look for the same one again at the
    /// next `&`. `open` is how many `&` there were since the last `<` or `>`
    /// before `text`; returns how many there are after it.
    fn escape(&self, text: &str, mut open: u64) -> u64 {
        let mut again = 0;
        for byte in text.bytes() {
            again += open;
            match byte {
                b'<' | b'>' => open = 0,
                b'&' | 0xC2 => open += 1,
                _ => {}
            }
        }
        self.looked_at_again.set(self.looked_at_again.get() + again);
        open
    }
}

/// An element (or a comment, which has no name). What's in it isn't kept.
struct Node {
    name: Option<QualName>,
    depth: Cell<usize>,
    /// If what was put in it last is text (more is added to that): how many
    /// `&` are open in it (see [`Seen::escape`]).
    last_text: Cell<Option<u64>>,
}

/// Takes what the parser finds, and only counts it.
struct Counting {
    document: Rc<Node>,
    seen: Rc<Seen>,
    /// Like `last_text`, for all text that's moved out of a table together.
    moved_text: Cell<Option<u64>>,
}

impl Counting {
    fn node(&self, name: Option<QualName>) -> Rc<Node> {
        self.seen.parts.set(self.seen.parts.get() + 1);
        Rc::new(Node { name, depth: Cell::new(0), last_text: Cell::new(None) })
    }

    fn place(&self, child: NodeOrText<Rc<Node>>, depth: usize, last_text: &Cell<Option<u64>>) {
        match child {
            NodeOrText::AppendNode(node) => {
                node.depth.set(depth);
                self.seen.depth.set(self.seen.depth.get().max(depth));
                last_text.set(None);
            }
            NodeOrText::AppendText(text) => {
                let before = last_text.get();
                if before.is_none() {
                    self.seen.parts.set(self.seen.parts.get() + 1);
                }
                last_text.set(Some(self.seen.escape(&text, before.unwrap_or(0))));
            }
        }
    }

    /// What's written inside a table but can't be there goes before it. All
    /// text that does counts as one.
    fn place_moved(&self, child: NodeOrText<Rc<Node>>, depth: usize) {
        match child {
            NodeOrText::AppendNode(_) => self.place(child, depth, &Cell::new(None)),
            NodeOrText::AppendText(_) => self.place(child, depth, &self.moved_text),
        }
    }
}

impl TreeSink for Counting {
    type Handle = Rc<Node>;
    type Output = ();
    type ElemName<'a> = &'a QualName;

    fn finish(self) {}

    fn parse_error(&self, _: Cow<'static, str>) {}

    fn get_document(&self) -> Rc<Node> {
        self.document.clone()
    }

    fn elem_name<'a>(&'a self, target: &'a Rc<Node>) -> &'a QualName {
        target.name.as_ref().expect("only asked of elements")
    }

    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, _: ElementFlags) -> Rc<Node> {
        self.seen.attributes(&attrs);
        self.node(Some(name))
    }

    fn create_comment(&self, _: StrTendril) -> Rc<Node> {
        self.node(None)
    }

    fn create_pi(&self, _: StrTendril, _: StrTendril) -> Rc<Node> {
        self.node(None)
    }

    fn append(&self, parent: &Rc<Node>, child: NodeOrText<Rc<Node>>) {
        self.place(child, parent.depth.get() + 1, &parent.last_text);
    }

    fn append_based_on_parent_node(&self, element: &Rc<Node>, prev: &Rc<Node>, child: NodeOrText<Rc<Node>>) {
        // Before `element`, or at the end of `prev`: whichever is deeper.
        self.place_moved(child, element.depth.get().max(prev.depth.get() + 1));
    }

    fn append_before_sibling(&self, sibling: &Rc<Node>, child: NodeOrText<Rc<Node>>) {
        self.place_moved(child, sibling.depth.get());
    }

    fn add_attrs_if_missing(&self, _: &Rc<Node>, attrs: Vec<Attribute>) {
        self.seen.attributes(&attrs);
    }

    fn get_template_contents(&self, target: &Rc<Node>) -> Rc<Node> {
        target.clone()
    }

    fn same_node(&self, x: &Rc<Node>, y: &Rc<Node>) -> bool {
        Rc::ptr_eq(x, y)
    }

    fn append_doctype_to_document(&self, _: StrTendril, _: StrTendril, _: StrTendril) {}

    fn set_quirks_mode(&self, _: QuirksMode) {}

    fn remove_from_parent(&self, _: &Rc<Node>) {}

    fn reparent_children(&self, _: &Rc<Node>, _: &Rc<Node>) {}
}

/// Whether the sanitizer can take `html`: it's not too much work, and its
/// attributes come to at most `max_attribute_bytes` once every tag is where
/// it goes.
pub(crate) fn is_fine(html: &str, max_attribute_bytes: usize) -> bool {
    is_fine_within(MAX_TIME, html, max_attribute_bytes)
}

fn is_fine_within(max_time: Duration, html: &str, max_attribute_bytes: usize) -> bool {
    let seen = Rc::new(Seen::default());
    let document = Rc::new(Node { name: None, depth: Cell::new(0), last_text: Cell::new(None) });
    let sink = Counting { document, seen: seen.clone(), moved_text: Cell::new(None) };
    // The way ammonia parses it.
    let mut parser = html5ever::parse_fragment(sink, Default::default(), QualName::new(None, ns!(html), local_name!("div")), vec![], false);
    let started = thread_time();
    let mut rest = html;
    while !rest.is_empty() {
        let (step, more) = rest.split_at(rest.ceil_char_boundary(STEP));
        rest = more;
        parser.process(StrTendril::from_slice(step));
        if seen.parts.get() > MAX_PARTS
            || seen.depth.get() > MAX_DEPTH
            || seen.attribute_bytes.get() > max_attribute_bytes
            || seen.looked_at_again.get() > MAX_LOOKED_AT_AGAIN
            || thread_time() - started > max_time
        {
            return false;
        }
    }
    parser.finish();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: usize = 1024;

    /// Without optimizations, all takes longer.
    fn is_fine(html: &str, max_attribute_bytes: usize) -> bool {
        is_fine_within(Duration::from_secs(30), html, max_attribute_bytes)
    }

    #[test]
    fn ordinary_html_is_fine() {
        assert!(is_fine("", 0));
        let page = "<h2>Install</h2>\n<p>Run <code>make</code>, see <a href=\"INSTALL.md\" title=\"x\">this</a>.</p>\n\
                    <table><tr><td>a</td><td>b</td></tr></table>\n<ul><li>one<ul><li>two</li></ul></li></ul>\n";
        assert!(is_fine(&page.repeat(5_000), 1024 * KIB), "{} KiB", page.len() * 5_000 / KIB);
        // Formatting left open once is only a mistake.
        assert!(is_fine(&format!("<b>oops {}", "<p>text</p>".repeat(1_000)), 1024 * KIB));
        assert!(is_fine(&"<blockquote>".repeat(50), KIB));
        // One long text is one part, whatever is in it.
        assert!(is_fine(&"é ".repeat(MAX_PARTS), 0));
    }

    #[test]
    fn what_grows_is_not() {
        let started = thread_time();
        // Each of 90 tags is opened again in each of 20,000 paragraphs.
        let open: String = (0..90).map(|n| format!("<font color={n}>")).collect();
        assert!(!is_fine(&format!("<p>{open}x</p>{}", "<p>x</p>".repeat(20_000)), 8192 * KIB), "too many parts");
        // A few parts, but a long attribute comes back with each.
        let long = format!("<p><b title=\"{}\">x</p>{}", "x".repeat(20 * KIB), "<p>x</p>".repeat(100));
        assert!(!is_fine(&long, 1024 * KIB));
        assert!(is_fine(&long, 4096 * KIB), "with room for it");
        // Depth: closing all of these takes the square of their number.
        assert!(!is_fine(&"<div>".repeat(200), KIB));
        assert!(!is_fine(&"<table><td>".repeat(200), KIB));
        assert!(!is_fine(&format!("{}{}", "<b><i>".repeat(5_000), "<p>x".repeat(5_000)), 1024 * KIB));
        let took = thread_time() - started;
        assert!(took < Duration::from_secs(10), "found out early: {took:?}");
    }

    #[test]
    fn what_takes_long_to_write_is_not() {
        // The square of the length: 19 seconds for these, in one text.
        let many = "&amp;x".repeat(500_000);
        assert!(!is_fine(&many, KIB));
        assert!(!is_fine(&format!("<p title=\"{many}\">"), 8192 * KIB), "in an attribute");
        assert!(!is_fine(&format!("<table>{}", "&amp;x<tr>".repeat(200_000)), KIB), "in text moved out of a table");
        // Not in many, or with others in between.
        assert!(is_fine(&format!("<p>{}</p>", "&amp;x".repeat(500)).repeat(1_000), KIB));
        assert!(is_fine(&"&amp;x&lt;".repeat(300_000), KIB));
    }

    #[test]
    fn slow_tags_are_not_waited_for() {
        // Each attribute is compared with those before it.
        let tag: String = (0..400_000).map(|n| format!(" a{n:x}")).collect();
        let started = thread_time();
        assert!(!is_fine_within(MAX_TIME, &format!("<a{tag}>"), 8192 * KIB));
        let took = thread_time() - started;
        assert!(took < 2 * MAX_TIME, "{took:?}");
    }
}
