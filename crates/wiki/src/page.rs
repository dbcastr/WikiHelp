//! One wiki page: cleaned sections, recipes, categories and soft redirects, from one parse.

use ego_tree::NodeRef;
use scraper::{ElementRef, Html, Node, Selector};
use wikihelp_core::Recipe;

use crate::recipes::{parse_recipe_table, recipe_line};
use crate::text::{
    TextBuf, has_class, heading_level, inline_text, is_block, is_dropped, is_sort_key,
};

/// Cleaned text under one heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// 0 for the lead text before the first heading, then 1, 2, ... in page order.
    pub ord: u32,
    /// Heading path, nested headings joined with " > "; empty for the lead.
    pub heading: String,
    pub text: String,
}

/// Everything the ingest needs from one HTML page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    /// Non-empty sections in page order.
    pub sections: Vec<Section>,
    /// Recipes from every `table.recipes` outside dropped elements, in page order (may repeat).
    pub recipes: Vec<Recipe>,
    /// Recipe rows left out (not on Desktop, malformed), with a short reason each.
    pub skipped_recipes: Vec<String>,
    /// Visible categories from the category links, e.g. "Weapon items", "Boss NPCs".
    pub categories: Vec<String>,
    /// For a `<meta http-equiv="refresh">` stub: the target path without fragment, decoded,
    /// e.g. `Torches` for the `Torch` page.
    pub soft_redirect: Option<String>,
}

/// Parses an HTML page.
pub fn parse_page(html: &str) -> Page {
    let doc = Html::parse_document(html);
    let soft_redirect = soft_redirect(&doc);
    let categories = categories(&doc);
    if soft_redirect.is_some() {
        return Page {
            soft_redirect,
            categories,
            ..Page::default()
        };
    }

    let root = content_root(&doc);
    let mut w = Walker::default();
    let mut buf = TextBuf::default();
    for child in root.children() {
        w.walk(child, &mut buf);
    }
    w.end_section(buf);

    let mut sections = Vec::with_capacity(w.sections.len());
    let mut next = 1;
    for (heading, text) in w.sections {
        if text.is_empty() {
            continue;
        }
        let ord = if heading.is_empty() && sections.is_empty() {
            0
        } else {
            next += 1;
            next - 1
        };
        sections.push(Section { ord, heading, text });
    }

    Page {
        sections,
        recipes: w.recipes,
        skipped_recipes: w.skipped,
        categories,
        soft_redirect: None,
    }
}

fn selector(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

/// The article body: `#mw-content-text`, else `<body>`, else the whole document.
fn content_root(doc: &Html) -> NodeRef<'_, Node> {
    for s in ["#mw-content-text", ".mw-parser-output", "body"] {
        if let Some(e) = doc.select(&selector(s)).next() {
            return *e;
        }
    }
    *doc.root_element()
}

fn categories(doc: &Html) -> Vec<String> {
    doc.select(&selector("#mw-normal-catlinks li"))
        .map(|li| inline_text(*li, &[]))
        .filter(|c| !c.is_empty())
        .collect()
}

fn soft_redirect(doc: &Html) -> Option<String> {
    let meta = doc.select(&selector("meta[http-equiv]")).find(|m| {
        m.value()
            .attr("http-equiv")
            .is_some_and(|v| v.eq_ignore_ascii_case("refresh"))
    })?;
    let content = meta.value().attr("content")?;
    let at = content.to_ascii_lowercase().find("url=")?;
    let url = content[at + 4..]
        .trim()
        .trim_matches(|c| c == '\'' || c == '"');
    let url = url.strip_prefix("./").unwrap_or(url);
    let path = url.split('#').next().unwrap_or("");
    let path = percent_decode(path);
    (!path.is_empty()).then_some(path)
}

/// Decodes `%XX` escapes (as used in the ZIM's relative links). Invalid escapes are kept.
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// An element holding one game mode's version of a value (`m-normal`, `m-expert`, ...).
fn is_mode_value(el: &scraper::node::Element) -> bool {
    el.classes().any(|c| c.starts_with("m-"))
}

/// Whether `e` and every other per-mode sibling say the same thing, so the Expert and Master
/// copies add nothing.
fn same_in_all_modes(e: ElementRef<'_>) -> bool {
    let Some(parent) = e.parent() else {
        return false;
    };
    let texts: Vec<String> = parent
        .children()
        .filter_map(ElementRef::wrap)
        .filter(|c| is_mode_value(c.value()))
        .map(|c| inline_text(*c, &[]))
        .collect();
    texts.len() > 1 && texts.windows(2).all(|w| w[0] == w[1])
}

#[derive(Default)]
struct Walker {
    /// Finished sections: (heading path, text).
    sections: Vec<(String, String)>,
    /// Open headings: (level, text).
    stack: Vec<(u8, String)>,
    recipes: Vec<Recipe>,
    skipped: Vec<String>,
    /// > 0 while rendering a table cell; headings there do not start sections.
    table_depth: usize,
    /// Nesting of <ul>/<ol>, for bullet indentation.
    list_depth: usize,
    /// > 0 inside an inline recipe extract (`.recipes.extract`), whose items are icons only.
    extract_depth: usize,
}

impl Walker {
    fn heading_path(&self) -> String {
        self.stack
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join(" > ")
    }

    fn end_section(&mut self, buf: TextBuf) {
        let heading = self.heading_path();
        self.sections.push((heading, buf.finish()));
    }

    fn start_section(&mut self, level: u8, title: String, buf: &mut TextBuf) {
        let done = std::mem::take(buf);
        self.end_section(done);
        while self.stack.last().is_some_and(|(l, _)| *l >= level) {
            self.stack.pop();
        }
        self.stack.push((level, title));
    }

    fn walk(&mut self, node: NodeRef<'_, Node>, buf: &mut TextBuf) {
        match node.value() {
            Node::Text(t) => buf.text(t),
            Node::Element(_) => self.element(ElementRef::wrap(node).unwrap(), buf),
            _ => {}
        }
    }

    fn children(&mut self, node: NodeRef<'_, Node>, buf: &mut TextBuf) {
        for c in node.children() {
            self.walk(c, buf);
        }
    }

    fn element(&mut self, e: ElementRef<'_>, buf: &mut TextBuf) {
        let extract = has_class(e.value(), "recipes") && has_class(e.value(), "extract");
        self.extract_depth += usize::from(extract);
        self.element_inner(e, buf);
        self.extract_depth -= usize::from(extract);
    }

    fn element_inner(&mut self, e: ElementRef<'_>, buf: &mut TextBuf) {
        let el = e.value();
        if is_dropped(el) || is_sort_key(*e) {
            return;
        }
        let name = el.name();
        if let Some(level) = heading_level(name) {
            let title = inline_text(*e, &[]);
            if self.table_depth == 0 && !title.is_empty() {
                self.start_section(level, title, buf);
            } else {
                buf.line(&title);
            }
            return;
        }
        if has_class(el, "rarity") {
            // The rarity is only an image; its link title says e.g. "Red (Rarity level: 10)".
            let label = e
                .descendants()
                .filter_map(ElementRef::wrap)
                .find_map(|d| d.value().attr("title").or_else(|| d.value().attr("alt")));
            if let Some(label) = label {
                buf.text(" ");
                buf.text(label);
            }
            return;
        }
        if has_class(el, "namesub") {
            // Infobox subtitle: "Eye of Cthulhu<span>First Form</span>".
            buf.text(" (");
            self.children(*e, buf);
            buf.text(")");
            return;
        }
        if has_class(el, "am") {
            // Amounts follow the item name with no space: "Pumpkin<span class=am>15</span>".
            buf.text(" (");
            self.children(*e, buf);
            buf.text(")");
            return;
        }
        if ["note", "note2", "note-text", "id"]
            .iter()
            .any(|c| has_class(el, c))
            || ["pc", "gc", "sc", "cc"].iter().any(|c| has_class(el, c))
        {
            // Notes ("Well Fed" "4 minutes"), internal IDs and coin denominations ("7 Gold"
            // "50 Silver") follow the previous text with no space in the markup.
            buf.soft_space();
        }
        if has_class(el, "i") && self.extract_depth > 0 && inline_text(*e, &[]).is_empty() {
            // Inline recipe extracts show items as icons only ("Crafting ( @ [icon] ):"); the
            // icon's link title names the item or station.
            if let Some(title) = e
                .descendants()
                .filter_map(ElementRef::wrap)
                .find_map(|d| d.value().attr("title"))
            {
                buf.text(" ");
                buf.text(title);
                buf.text(" ");
            }
            return;
        }
        if has_class(el, "i")
            && e.prev_sibling()
                .and_then(ElementRef::wrap)
                .is_some_and(|p| has_class(p.value(), "i"))
        {
            // Item entries side by side with nothing between them: "Lesser Healing Potion,
            // Healing Potion" rather than "Lesser Healing PotionHealing Potion".
            buf.separator(", ");
        }
        if has_class(el, "tag")
            && e.prev_siblings()
                .filter_map(ElementRef::wrap)
                .next()
                .is_some_and(|p| has_class(p.value(), "tag"))
        {
            // Infobox tags: "Type: Weapon, Crafting material".
            buf.separator(", ");
        }
        if has_class(el, "m-expert")
            || has_class(el, "m-master")
            || has_class(el, "m-expert-master")
        {
            if same_in_all_modes(e) {
                // "Inflicts debuff" once, not once per game mode.
                return;
            }
            let after_mode_value = e
                .prev_siblings()
                .filter_map(ElementRef::wrap)
                .next()
                .is_some_and(|p| is_mode_value(p.value()));
            let in_mode_content = e
                .parent()
                .and_then(ElementRef::wrap)
                .is_some_and(|p| has_class(p.value(), "mode-content"));
            if after_mode_value || in_mode_content {
                // Classic / Expert / Master values side by side, as the wiki's own "15/30/45"
                // (values already split by a "/" separator span are left alone).
                buf.separator(" / ");
            }
        }
        match name {
            "br" => buf.newline(),
            "ul" if has_class(el, "drops") => self.drops(e, buf),
            "table" if has_class(el, "recipes") => self.recipe_table(e, buf),
            "table" => self.table(e, buf),
            "li" => {
                buf.list_item(self.list_depth.max(1));
                self.children(*e, buf);
                buf.newline();
            }
            "ul" | "ol" => {
                self.list_depth += 1;
                buf.newline();
                self.children(*e, buf);
                buf.newline();
                self.list_depth -= 1;
            }
            "tr" | "td" | "th" | "thead" | "tbody" | "tfoot" => {
                // Stray table parts outside a <table> (malformed HTML): treat as blocks.
                buf.newline();
                self.children(*e, buf);
                buf.newline();
            }
            _ if is_block(name) => {
                buf.newline();
                self.children(*e, buf);
                buf.newline();
            }
            _ => self.children(*e, buf),
        }
    }

    /// Infobox drop lists: `<li><div>item (amount)</div><div>rate</div></li>` -> "item: rate".
    fn drops(&mut self, list: ElementRef<'_>, buf: &mut TextBuf) {
        buf.newline();
        for li in list.children().filter_map(ElementRef::wrap) {
            if is_dropped(li.value()) {
                continue;
            }
            let mut parts = Vec::new();
            for part in li.children() {
                let mut b = TextBuf::inline();
                self.walk(part, &mut b);
                let t = b.finish();
                if !t.is_empty() {
                    parts.push(t);
                }
            }
            if !parts.is_empty() {
                buf.line(&parts.join(": "));
            }
        }
        buf.newline();
    }

    fn recipe_table(&mut self, table: ElementRef<'_>, buf: &mut TextBuf) {
        let parsed = parse_recipe_table(table);
        if parsed.standard {
            buf.newline();
            for r in &parsed.recipes {
                buf.line(&recipe_line(r));
            }
        } else {
            // Extra columns (tooltip, duration...) would be lost in recipe lines.
            self.table(table, buf);
        }
        self.recipes.extend(parsed.recipes);
        self.skipped.extend(parsed.skipped);
    }

    /// Renders a table one row per line: "Header: a | b" for rows that start with a header
    /// cell, "a | b | c" otherwise.
    fn table(&mut self, table: ElementRef<'_>, buf: &mut TextBuf) {
        self.table_depth += 1;
        buf.newline();
        for child in table.children().filter_map(ElementRef::wrap) {
            match child.value().name() {
                "caption" => {
                    let mut b = TextBuf::inline();
                    self.children(*child, &mut b);
                    buf.line(&b.finish());
                }
                "tr" => self.row(child, buf),
                "thead" | "tbody" | "tfoot" => {
                    for tr in child.children().filter_map(ElementRef::wrap) {
                        if tr.value().name() == "tr" {
                            self.row(tr, buf);
                        }
                    }
                }
                _ => {}
            }
        }
        buf.newline();
        self.table_depth -= 1;
    }

    fn row(&mut self, tr: ElementRef<'_>, buf: &mut TextBuf) {
        if is_dropped(tr.value()) {
            return;
        }
        let mut cells: Vec<(bool, String)> = Vec::new();
        let mut total = 0;
        for cell in tr.children().filter_map(ElementRef::wrap) {
            let name = cell.value().name();
            if !matches!(name, "td" | "th") || is_dropped(cell.value()) {
                continue;
            }
            total += 1;
            let mut b = TextBuf::inline();
            self.children(*cell, &mut b);
            let text = b.finish();
            if !text.is_empty() {
                cells.push((name == "th", text));
            }
        }
        let line = match cells.as_slice() {
            [] => return,
            // A label whose value was only an image or a sound player.
            [(true, _)] if total > 1 => return,
            [(true, head), rest @ ..] if !rest.is_empty() && !rest[0].0 => {
                let rest: Vec<&str> = rest.iter().map(|(_, t)| t.as_str()).collect();
                format!("{head}: {}", rest.join(" | "))
            }
            _ => cells
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" | "),
        };
        buf.line(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(
            percent_decode("Category%3AWeapon_items"),
            "Category:Weapon_items"
        );
        assert_eq!(percent_decode("Night%27s_Edge"), "Night's_Edge");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("a%zzb"), "a%zzb");
    }
}
