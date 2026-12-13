//! Plain-text rendering of an HTML subtree: whitespace collapsing, block breaks, and the rules
//! for which elements are dropped (scripts, styles, images, navigation boxes and other chrome).

use ego_tree::NodeRef;
use scraper::Node;
use scraper::node::Element;

/// Elements dropped with everything inside them.
const DROP_TAGS: &[&str] = &[
    "script", "style", "noscript", "link", "meta", "head", "title", "img", "picture", "audio",
    "video", "source", "track", "svg", "map", "iframe", "object", "embed", "input", "button",
    "select", "textarea", "template",
];

/// Classes that mark navigation boxes, editor chrome, image galleries and other non-content.
const DROP_CLASSES: &[&str] = &[
    // Navigation boxes ("ranger" navboxes on wiki.gg, classic navboxes, anything the wiki
    // itself marks as not searchable).
    "navbox",
    "ranger-navbox",
    "navigation-not-searchable",
    // Table of contents, edit links, collapse toggles.
    "toc",
    "mw-editsection",
    "mw-collapsible-toggle-placeholder",
    "collapsible-toggle-wrapper",
    // Footnote markers and the reference list.
    "reference",
    "references",
    "reflist",
    "mw-references-wrap",
    "mw-cite-backlink",
    // Maintenance / version banners ("This is the main page whose information applies to...").
    "message-box",
    // Version icons next to item names: "(Desktop, Console and Mobile versions)".
    "eico",
    "version-note",
    // Images, galleries, crafting-tree diagrams, mode tabs. (Sound players are not dropped:
    // their <audio> goes with DROP_TAGS, their visible `.sound-title` such as "roar" stays.)
    "thumb",
    "gallery",
    "imageother",
    "crafting-tree",
    "diagram",
    "modetabs",
    // Notices that are not article content: "This table requires JavaScript to be enabled...",
    // "This content is transcluded from ...", and the {{info request}} box.
    "nojs-message",
    "transclude-box",
    "info-request",
    "catlinks",
    "printfooter",
    // The "This page is issued from Terraria Wiki..." licence footer added by mwoffliner.
    "zim-footer",
    "mw-empty-elt",
];

/// Elements that start and end on their own line.
const BLOCK_TAGS: &[&str] = &[
    "p",
    "div",
    "section",
    "article",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "blockquote",
    "pre",
    "caption",
    "figure",
    "figcaption",
    "center",
    "hr",
    "details",
    "summary",
];

pub(crate) fn has_class(el: &Element, class: &str) -> bool {
    el.classes().any(|c| c == class)
}

/// A hidden sort key: `<s><span class="eil">Gold Chest</span></s>` in drop and entity tables,
/// which repeats the visible name ("Gold ChestGold Chest"). The visible name also uses `.eil`,
/// so only the `<s>` wrapper marks the key.
pub(crate) fn is_sort_key(node: NodeRef<'_, Node>) -> bool {
    match node.value() {
        Node::Element(el) if el.name() == "s" => node.children().any(|c| match c.value() {
            Node::Element(child) => has_class(child, "eil"),
            _ => false,
        }),
        _ => false,
    }
}

/// Whether an element (and its subtree) is left out of the text.
pub(crate) fn is_dropped(el: &Element) -> bool {
    if DROP_TAGS.contains(&el.name()) {
        return true;
    }
    if el.classes().any(|c| DROP_CLASSES.contains(&c)) {
        return true;
    }
    // Infobox image and sound sections: <div class="section images">.
    if has_class(el, "section") && (has_class(el, "images") || has_class(el, "sounds")) {
        return true;
    }
    if matches!(
        el.id(),
        Some("toc" | "catlinks" | "mw-navigation" | "footer")
    ) {
        return true;
    }
    if let Some(style) = el.attr("style") {
        let compact: String = style.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("display:none") {
            return true;
        }
    }
    false
}

pub(crate) fn is_block(name: &str) -> bool {
    BLOCK_TAGS.contains(&name)
}

pub(crate) fn heading_level(name: &str) -> Option<u8> {
    match name {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

/// Text accumulator that collapses whitespace.
///
/// In block mode, line breaks are kept (one per block, no blank lines). In inline mode (table
/// cells, recipe cells, headings) everything ends up on one line.
#[derive(Debug, Default)]
pub(crate) struct TextBuf {
    s: String,
    pending_space: bool,
    /// Separator (", ", " / ") written only if more text follows on the same line.
    pending_sep: Option<&'static str>,
    inline: bool,
}

impl TextBuf {
    pub fn inline() -> Self {
        Self {
            inline: true,
            ..Self::default()
        }
    }

    fn at_line_start(&self) -> bool {
        self.s.is_empty() || self.s.ends_with('\n')
    }

    /// Whether the current line has text (not just nothing or a "-" bullet).
    fn line_has_text(&self) -> bool {
        let line = &self.s[self.s.rfind('\n').map_or(0, |i| i + 1)..];
        !matches!(line.trim_start(), "" | "-")
    }

    pub fn text(&mut self, t: &str) {
        for c in t.chars() {
            if c.is_whitespace() || c == '\u{200b}' {
                self.pending_space = true;
            } else {
                if let Some(sep) = self.pending_sep.take() {
                    self.emit_separator(sep);
                }
                if self.pending_space && !self.at_line_start() {
                    self.s.push(' ');
                }
                self.pending_space = false;
                self.s.push(c);
            }
        }
    }

    /// Ends the current line (a space in inline mode). A pending separator is dropped at a
    /// line break, so it never starts or ends a line on its own.
    pub fn newline(&mut self) {
        if self.inline {
            self.pending_space = true;
        } else {
            if !self.at_line_start() {
                self.s.push('\n');
            }
            self.pending_space = false;
            self.pending_sep = None;
        }
    }

    /// Puts a separator such as ", " or " / " between the previous text and the next. It is
    /// written only if more text follows on the same line; nothing happens at the start of a
    /// line (or right after a bullet).
    pub fn separator(&mut self, sep: &'static str) {
        if self.line_has_text() {
            self.pending_sep = Some(sep);
        }
    }

    /// Writes a pending separator, unless the text already ends with it (no ",," or "//") or
    /// it is a comma right after ":", "(", ";" or "/".
    fn emit_separator(&mut self, sep: &str) {
        let mark = sep.trim();
        if self.s.ends_with(mark) || (mark == "," && self.s.ends_with([':', '(', ';', '/'])) {
            return;
        }
        if sep.starts_with(' ') {
            self.s.push(' ');
        }
        self.s.push_str(mark);
        self.pending_space = sep.ends_with(' ');
    }

    /// A space before the next text, but only after a letter or digit: "7 Gold" "50 Silver"
    /// becomes "7 Gold 50 Silver", while "(" "25 Silver" stays "(25 Silver".
    pub fn soft_space(&mut self) {
        if self.s.chars().last().is_some_and(char::is_alphanumeric) {
            self.pending_space = true;
        }
    }

    /// Starts a list item: a "- " bullet on its own line, indented two spaces per nesting
    /// level below the first (`depth` 1 = top level), or ", " between items inline.
    pub fn list_item(&mut self, depth: usize) {
        if self.inline {
            self.separator(", ");
        } else {
            self.newline();
            for _ in 1..depth {
                self.s.push_str("  ");
            }
            self.s.push('-');
        }
        self.pending_space = true;
    }

    /// Writes a finished line of text on its own line.
    pub fn line(&mut self, t: &str) {
        self.newline();
        self.text(t);
        self.newline();
    }

    pub fn finish(self) -> String {
        let mut s = self.s;
        // Drop bullets that ended up with nothing after them.
        let cleaned: Vec<&str> = s
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.is_empty() && l.trim_start() != "-")
            .collect();
        s = cleaned.join("\n");
        let s = s.trim_matches(|c: char| c == ',' || c.is_whitespace());
        s.to_string()
    }
}

/// Plain one-line text of a subtree, applying the drop rules plus `skip_classes`.
/// Used for recipe cells, captions and headings.
pub(crate) fn inline_text(node: NodeRef<'_, Node>, skip_classes: &[&str]) -> String {
    fn walk(node: NodeRef<'_, Node>, skip: &[&str], buf: &mut TextBuf) {
        match node.value() {
            Node::Text(t) => buf.text(t),
            Node::Element(el) => {
                if is_dropped(el) || is_sort_key(node) || el.classes().any(|c| skip.contains(&c)) {
                    return;
                }
                let name = el.name();
                let block = name == "br" || name == "li" || is_block(name);
                if block {
                    buf.newline();
                }
                for c in node.children() {
                    walk(c, skip, buf);
                }
                if block {
                    buf.newline();
                }
            }
            _ => {}
        }
    }
    let mut buf = TextBuf::inline();
    for c in node.children() {
        walk(c, skip_classes, &mut buf);
    }
    buf.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_whitespace_and_blocks() {
        let mut b = TextBuf::default();
        b.text("  Hello \n  world ");
        b.newline();
        b.newline();
        b.text("next");
        b.list_item(1);
        b.text(" item");
        b.list_item(2);
        b.text("nested");
        b.list_item(1);
        assert_eq!(b.finish(), "Hello world\nnext\n- item\n  - nested");
    }

    #[test]
    fn separators_only_between_text() {
        let mut b = TextBuf::default();
        b.separator(" / "); // line start: nothing
        b.text("a");
        b.separator(" / ");
        b.newline(); // dropped at the line break
        b.text("b");
        b.separator(", ");
        b.separator(", ");
        b.text("c");
        b.list_item(1);
        b.separator(" / "); // right after a bullet: nothing
        b.text("d:");
        b.separator(", "); // no comma after ":"
        b.text(" e/");
        b.separator(" / "); // already ends with "/"
        b.text("f");
        b.separator(", "); // nothing follows
        assert_eq!(b.finish(), "a\nb, c\n- d: e/f");
    }

    #[test]
    fn soft_space_only_after_alphanumerics() {
        let mut b = TextBuf::inline();
        b.text("7 Gold");
        b.soft_space();
        b.text("50 Silver (");
        b.soft_space();
        b.text("25)");
        assert_eq!(b.finish(), "7 Gold 50 Silver (25)");
    }

    #[test]
    fn inline_mode_joins_items() {
        let mut b = TextBuf::inline();
        b.list_item(1);
        b.text("a");
        b.list_item(1);
        b.text("b");
        b.newline();
        b.text("c");
        assert_eq!(b.finish(), "a, b c");
    }
}
