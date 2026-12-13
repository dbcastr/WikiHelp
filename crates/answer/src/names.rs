//! In-memory index of page titles, aliases (redirects) and recipe results, used to spot the
//! things a question names, including misheard ones.
//!
//! Matching works on n-grams of question tokens and, in order of preference:
//! exact title, exact alias, the same letters with different spacing ("moonlord", "plant era"),
//! a variant of the title ("Guide" for "Guide (NPC)", "Dungeon" for "The Dungeon",
//! "Walkthrough" for "Guide:Walkthrough"), a plural ("hellstone bars"), and finally a close
//! spelling ("hermies boots", "eye of cthulu", "zenath"). Longer matches win over shorter ones.

use std::collections::{HashMap, HashSet};

use wikihelp_core::normalize_name;

/// What a name points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Page {
        id: i64,
        source: String,
        title: String,
    },
    /// A recipe result that has no page of its own.
    RecipeResult { source: String, result: String },
}

impl Target {
    pub(crate) fn name(&self) -> &str {
        match self {
            Target::Page { title, .. } => title,
            Target::RecipeResult { result, .. } => result,
        }
    }
}

/// Quality of a name, lower is better.
const TITLE: u8 = 0;
const ALIAS: u8 = 1;
const VARIANT: u8 = 2;
/// Added when only the letters match, not the spacing.
const SPACING_PENALTY: u8 = 1;
/// Added for a plural match.
const PLURAL_PENALTY: u8 = 2;
/// Added for a fuzzy match, plus the edit distance.
const FUZZY_PENALTY: u8 = 3;
/// Added to names of "X may refer to" pages, so a real page with the same name wins.
const DISAMBIGUATION_PENALTY: u8 = 3;

/// Longest name, in question tokens, that is looked for.
const MAX_NGRAM: usize = 6;

/// Words a misheard name never starts with. Other short words may ("her mees boots" is
/// "Hermes Boots").
const NEVER_NAME_START: &[&str] = &[
    "the", "a", "an", "i", "you", "we", "me", "my", "your", "it", "its", "that", "this", "do",
    "does", "did", "is", "are", "was", "can", "could", "should", "would", "will", "to", "of",
    "for", "in", "on", "at", "with", "from", "by", "about", "and", "or", "how", "what", "where",
    "who", "which", "when", "why", "get", "got", "find", "craft", "make", "beat", "kill", "defeat",
    "fight", "summon", "spawn", "buy", "sell", "drop", "drops", "use",
];

struct Entry {
    spaced: String,
    /// The name's letters, spelled the way they sound (see [`fold`]); fuzzy matching works
    /// on these.
    folded: Vec<char>,
    target: usize,
    base: u8,
}

/// A name found in a question: tokens `start..end` refer to `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EntityMatch {
    pub target: Target,
    pub start: usize,
    pub end: usize,
    pub quality: u8,
    /// The normalized title, alias or variant that matched, e.g. "mythril anvil".
    pub name: String,
}

#[derive(Default)]
pub(crate) struct NameIndex {
    targets: Vec<Target>,
    page_targets: HashMap<i64, usize>,
    entries: Vec<Entry>,
    by_compact: HashMap<String, Vec<usize>>,
    /// Names by their content words only ("brain cthulhu" for "Brain of Cthulhu"), so "brain
    /// of the cthulhu" still finds it.
    by_content: HashMap<String, Vec<usize>>,
    by_len: HashMap<usize, Vec<usize>>,
    disambiguation: HashSet<i64>,
}

/// One candidate match.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    start: usize,
    end: usize,
    target: usize,
    quality: u8,
    entry: usize,
    /// A sound-alike match rather than the name as written.
    fuzzy: bool,
}

impl NameIndex {
    /// Marks "X may refer to" pages. Call before adding pages and aliases.
    pub(crate) fn mark_disambiguation(&mut self, ids: impl IntoIterator<Item = i64>) {
        self.disambiguation.extend(ids);
    }

    pub(crate) fn is_disambiguation(&self, id: i64) -> bool {
        self.disambiguation.contains(&id)
    }

    fn penalty(&self, id: i64) -> u8 {
        if self.is_disambiguation(id) {
            DISAMBIGUATION_PENALTY
        } else {
            0
        }
    }

    pub(crate) fn add_page(&mut self, id: i64, source: &str, title: &str) {
        let t = self.page_target(id, source, title);
        self.add_name(title, t, TITLE + self.penalty(id));
    }

    pub(crate) fn add_alias(&mut self, alias: &str, id: i64, source: &str, title: &str) {
        let t = self.page_target(id, source, title);
        self.add_name(alias, t, ALIAS + self.penalty(id));
    }

    /// The page a name exactly refers to (title or alias), preferring real pages over
    /// disambiguation pages.
    pub(crate) fn lookup(&self, name: &str) -> Option<Target> {
        let list = self.by_compact.get(&compact(&normalize_name(name)))?;
        list.iter()
            .map(|&i| &self.entries[i])
            .min_by_key(|e| e.base)
            .map(|e| self.targets[e.target].clone())
    }

    /// Adds a recipe result, unless a page or alias already has that name.
    pub(crate) fn add_recipe_result(&mut self, source: &str, result: &str) {
        let compact = compact(&normalize_name(result));
        if compact.is_empty() || self.by_compact.contains_key(&compact) {
            return;
        }
        let t = self.targets.len();
        self.targets.push(Target::RecipeResult {
            source: source.to_owned(),
            result: result.to_owned(),
        });
        self.add_name(result, t, VARIANT);
    }

    fn page_target(&mut self, id: i64, source: &str, title: &str) -> usize {
        if let Some(&t) = self.page_targets.get(&id) {
            return t;
        }
        let t = self.targets.len();
        self.targets.push(Target::Page {
            id,
            source: source.to_owned(),
            title: title.to_owned(),
        });
        self.page_targets.insert(id, t);
        t
    }

    fn add_name(&mut self, name: &str, target: usize, base: u8) {
        let norm = normalize_name(name);
        self.add_key(&norm, target, base);
        // "Guide (NPC)" -> "guide"
        if let Some(i) = name.find('(') {
            self.add_key(&normalize_name(&name[..i]), target, VARIANT.max(base));
        }
        // "Guide:Walkthrough" -> "walkthrough"
        if let Some(i) = name.rfind(':') {
            self.add_key(&normalize_name(&name[i + 1..]), target, VARIANT.max(base));
        }
        // "The Dungeon" -> "dungeon"
        if let Some(rest) = norm.strip_prefix("the ") {
            self.add_key(rest, target, VARIANT.max(base));
        }
    }

    fn add_key(&mut self, spaced: &str, target: usize, base: u8) {
        let key = compact(spaced);
        if key.is_empty() {
            return;
        }
        if let Some(list) = self.by_compact.get(&key) {
            for &i in list {
                let e = &mut self.entries[i];
                if e.target == target {
                    if base < e.base {
                        e.base = base;
                        e.spaced = spaced.to_owned();
                    }
                    return;
                }
            }
        }
        let idx = self.entries.len();
        let words: Vec<&str> = spaced.split(' ').collect();
        let folded = fold_words(&words);
        self.by_len.entry(folded.len()).or_default().push(idx);
        if let Some(content) = content_key(&words)
            && content != key
        {
            self.by_content.entry(content).or_default().push(idx);
        }
        self.by_compact.entry(key).or_default().push(idx);
        self.entries.push(Entry {
            spaced: spaced.to_owned(),
            folded,
            target,
            base,
        });
    }

    /// Finds up to `max` names in `toks`, best first by span length and quality, returned in
    /// question order. `is_stop` marks words that cannot be a name on their own; `is_rare`
    /// says whether a single word is rare in the wiki text (only rare words are fuzzy-matched,
    /// so ordinary English words are never "corrected" into item names).
    pub(crate) fn find(
        &self,
        toks: &[String],
        is_stop: &dyn Fn(&str) -> bool,
        is_rare: &mut dyn FnMut(&str) -> bool,
        max: usize,
    ) -> Vec<EntityMatch> {
        let mut cands: Vec<Candidate> = Vec::new();
        for start in 0..toks.len() {
            for end in (start + 1)..=(start + MAX_NGRAM).min(toks.len()) {
                let gram = &toks[start..end];
                if gram.iter().all(|t| is_stop(t)) {
                    continue;
                }
                let spaced = gram.join(" ");
                let key = gram.concat();
                let before = cands.len();
                self.exact(&spaced, &key, 0, start, end, &mut cands);
                if cands.len() == before && key.chars().count() > 4 {
                    if let Some(stem) = key.strip_suffix('s') {
                        self.exact("", stem, PLURAL_PENALTY, start, end, &mut cands);
                    }
                    if cands.len() == before
                        && let Some(stem) = key.strip_suffix("es")
                    {
                        self.exact("", stem, PLURAL_PENALTY, start, end, &mut cands);
                    }
                }
                // The same content words with other small words between ("brain of the
                // cthulhu"): as good as a variant of the name.
                if cands.len() == before
                    && let Some(content) =
                        content_key(&gram.iter().map(String::as_str).collect::<Vec<_>>())
                    && let Some(list) = self.by_content.get(&content)
                {
                    for &i in list {
                        let e = &self.entries[i];
                        cands.push(Candidate {
                            start,
                            end,
                            target: e.target,
                            quality: VARIANT.max(e.base) + SPACING_PENALTY,
                            entry: i,
                            fuzzy: false,
                        });
                    }
                }
                if cands.len() == before {
                    let words: Vec<&str> = gram.iter().map(String::as_str).collect();
                    let folded = fold_words(&words);
                    if let Some(max_dist) = fuzzy_limit(gram, &folded, is_stop, is_rare) {
                        self.fuzzy(&folded, max_dist, start, end, &mut cands);
                        let mut last_rare = None;
                        let mut i = before;
                        while i < cands.len() {
                            if self.last_word_fits(gram, cands[i].entry, &mut last_rare, is_rare) {
                                i += 1;
                            } else {
                                cands.swap_remove(i);
                            }
                        }
                    }
                }
            }
        }

        // Longest span first, not counting a leading article; then the match without the
        // article ("the eye of cthulhu" means the boss "Eye of Cthulhu", not the yoyo "The Eye
        // of Cthulhu"); then best quality; then earliest.
        let article =
            |c: &Candidate| usize::from(matches!(toks[c.start].as_str(), "the" | "a" | "an"));
        let span = |c: &Candidate| c.end - c.start - article(c);
        cands.sort_by(|a, b| {
            span(b)
                .cmp(&span(a))
                .then(article(a).cmp(&article(b)))
                .then(a.quality.cmp(&b.quality))
                .then(a.start.cmp(&b.start))
        });
        let exact: Vec<Candidate> = cands.iter().filter(|c| !c.fuzzy).copied().collect();
        let mut taken = vec![false; toks.len()];
        let mut seen = HashSet::new();
        let mut chosen: Vec<Candidate> = Vec::new();
        let all = cands.clone();
        for c in cands {
            if chosen.len() == max {
                break;
            }
            if taken[c.start..c.end].iter().any(|&x| x) {
                continue;
            }
            if c.fuzzy && !self.may_replace_exact(&c, &exact, toks, is_rare) {
                continue;
            }
            if !seen.insert(c.target) {
                continue;
            }
            taken[c.start..c.end].iter_mut().for_each(|x| *x = true);
            chosen.push(c);
        }
        // A page titled "The X" that lost to X only because of its article ("the axe" is
        // Axes, "the eye of cthulhu" the boss) still comes along, after X, so it is never lost.
        for c in &all {
            if chosen.len() == max {
                break;
            }
            let titled = !c.fuzzy && c.quality == TITLE && article(c) == 1;
            if titled
                && !seen.contains(&c.target)
                && chosen
                    .iter()
                    .any(|w| w.start == c.start + 1 && w.end == c.end && w.target != c.target)
            {
                seen.insert(c.target);
                chosen.push(Candidate {
                    start: c.start + 1,
                    ..*c
                });
            }
        }
        chosen.sort_by_key(|c| c.start);
        chosen
            .into_iter()
            .map(|c| EntityMatch {
                target: self.targets[c.target].clone(),
                name: self.entries[c.entry].spaced.clone(),
                start: c.start,
                end: c.end,
                quality: c.quality,
            })
            .collect()
    }

    /// Whether a sound-alike's last word fits its name. When the name has as many words as
    /// the phrase, the phrase's last word must be the name's last word give or take one
    /// letter ("wall of flash" is Wall of Flesh), or a word the wiki hardly uses ("lunatic
    /// cultest"); an everyday word is not misheard into another ("wall of flesh fast" is not
    /// Wall of Flesh Mask, "wizard fast" not Wizard Hat). A phrase whose words join into a
    /// shorter name ("plant terra" into Plantera) is fine.
    fn last_word_fits(
        &self,
        gram: &[String],
        entry: usize,
        last_rare: &mut Option<bool>,
        is_rare: &mut dyn FnMut(&str) -> bool,
    ) -> bool {
        if gram.len() < 2 {
            return true;
        }
        let name: Vec<&str> = self.entries[entry].spaced.split(' ').collect();
        if name.len() < gram.len() {
            return true;
        }
        let said = gram[gram.len() - 1].as_str();
        let own = name[name.len() - 1];
        if edit_distance_within(&fold_words(&[said]), &fold_words(&[own]), 1).is_some() {
            return true;
        }
        *last_rare.get_or_insert_with(|| is_rare(said))
    }

    /// Whether sound-alike `c` may take the place of the exact names it overlaps. It may when
    /// each of them is one of:
    /// - a "may refer to" page;
    /// - a name it contains, with every other word of the phrase a word of its name, close to
    ///   one ("wall of flash" may take "Wall": "flash" sounds like "flesh"), or rare in the
    ///   wiki ("her mees boots" may take "Boots": "mees" is no real word);
    /// - anything, when the phrase ends on a word of its own name ("anchor shield" may take
    ///   "Anchor" as Ankh Shield);
    ///
    /// or when the exact names are single words that together cover the whole phrase and the
    /// sound-alike joins them into a shorter name ("plant terra" is Plantera, not Plants and
    /// Terra).
    /// So "mechanic vs" never becomes Mechanisms, nor "soul of flight vs" Soul of Light.
    fn may_replace_exact(
        &self,
        c: &Candidate,
        exact: &[Candidate],
        toks: &[String],
        is_rare: &mut dyn FnMut(&str) -> bool,
    ) -> bool {
        let overlapping: Vec<&Candidate> = exact
            .iter()
            .filter(|x| x.start < c.end && c.start < x.end)
            .collect();
        if overlapping.is_empty() {
            return true;
        }
        let small = |x: &Candidate| {
            x.end - x.start == 1
                || matches!(&self.targets[x.target], Target::Page { id, .. } if self.is_disambiguation(*id))
        };
        let own_words: Vec<&str> = self.entries[c.entry].spaced.split(' ').collect();
        let covered =
            (c.start..c.end).all(|i| overlapping.iter().any(|x| x.start <= i && i < x.end));
        let joins = own_words.len() < c.end - c.start;
        if joins && covered && overlapping.iter().all(|x| small(x)) {
            return true;
        }
        // Ends on a word of its own name, and every word is part of that name, sounds like a
        // word of it, or belongs to the exact names it replaces ("anchor shield": "anchor"
        // sounds like "ankh"; not "zenith vs seed", where "vs" is none of these).
        let sounds_like = |w: &str| {
            w.len() >= 4
                && own_words.iter().any(|o| {
                    edit_distance_within(&fold_words(&[w]), &fold_words(&[o]), 2).is_some()
                })
        };
        let explained = (c.start..c.end).all(|i| {
            own_words.contains(&toks[i].as_str())
                || crate::text::is_function_word(&toks[i])
                || sounds_like(&toks[i])
                || overlapping.iter().any(|x| x.start <= i && i < x.end)
        });
        if explained && own_words.contains(&toks[c.end - 1].as_str()) {
            return true;
        }
        overlapping.iter().all(|x| {
            if matches!(&self.targets[x.target], Target::Page { id, .. } if self.is_disambiguation(*id)) {
                return true;
            }
            self.contains_name(c.entry, x.entry)
                && (c.start..c.end)
                    .filter(|&i| i < x.start || i >= x.end)
                    .map(|i| toks[i].as_str())
                    .filter(|w| {
                        !crate::text::is_function_word(w)
                            && !own_words.contains(w)
                            && !sounds_like(w)
                    })
                    .all(&mut *is_rare)
        })
    }

    /// Whether every word of entry `inner`'s name is a word of entry `outer`'s name ("boots"
    /// is part of "hermes boots"; "mechanic" is not part of "mechanisms", and "cluster rocket
    /// i" is not part of "cluster rocket ii").
    fn contains_name(&self, outer: usize, inner: usize) -> bool {
        let outer: Vec<&str> = self.entries[outer].spaced.split(' ').collect();
        self.entries[inner]
            .spaced
            .split(' ')
            .all(|w| outer.contains(&w))
    }

    fn exact(
        &self,
        spaced: &str,
        key: &str,
        penalty: u8,
        start: usize,
        end: usize,
        out: &mut Vec<Candidate>,
    ) {
        let Some(list) = self.by_compact.get(key) else {
            return;
        };
        for &i in list {
            let e = &self.entries[i];
            let spacing = if e.spaced == spaced {
                0
            } else {
                SPACING_PENALTY
            };
            out.push(Candidate {
                start,
                end,
                target: e.target,
                quality: e.base + spacing + penalty,
                entry: i,
                fuzzy: false,
            });
        }
    }

    /// Names whose sound-alike spelling is within `max_dist` edits of the n-gram's.
    fn fuzzy(
        &self,
        folded: &[char],
        max_dist: usize,
        start: usize,
        end: usize,
        out: &mut Vec<Candidate>,
    ) {
        let Some(&first) = folded.first() else {
            return;
        };
        let lo = folded.len().saturating_sub(max_dist);
        for len in lo..=folded.len() + max_dist {
            let Some(list) = self.by_len.get(&len) else {
                continue;
            };
            for &i in list {
                let e = &self.entries[i];
                if e.folded[0] != first {
                    continue;
                }
                if let Some(d) = edit_distance_within(folded, &e.folded, max_dist) {
                    out.push(Candidate {
                        start,
                        end,
                        target: e.target,
                        quality: e.base + FUZZY_PENALTY + d as u8,
                        entry: i,
                        fuzzy: true,
                    });
                }
            }
        }
    }
}

fn compact(spaced: &str) -> String {
    spaced.split(' ').collect()
}

/// A name's content words run together, when it has at least two ("brain of cthulhu" ->
/// "braincthulhu").
fn content_key(words: &[&str]) -> Option<String> {
    let small = |w: &str| w.is_empty() || crate::text::is_function_word(w);
    // Small words are skipped only inside a name, never at its ends: "get a magic mirror"
    // is not "Any Magic Mirror".
    if small(words.first()?) || small(words.last()?) {
        return None;
    }
    let content: Vec<&str> = words.iter().copied().filter(|w| !small(w)).collect();
    (content.len() >= 2 && content.len() < words.len()).then(|| content.concat())
}

/// [`fold`] applied to each word separately, so letters are never merged across words:
/// "soul of flight" stays "soulofflight", apart from "soul of light". A plural "s" is dropped
/// from each longer word, so "soles of flight" is as close as "sole of flight".
fn fold_words(words: &[&str]) -> Vec<char> {
    words
        .iter()
        .flat_map(|w| {
            let w = if w.len() > 3 {
                w.strip_suffix('s').unwrap_or(w)
            } else {
                w
            };
            fold(w)
        })
        .collect()
}

/// Spells letters the way they sound, so misheard names land close to the real ones:
/// "sceletron" -> "skeletron", "zenyth" -> "senith" (as "zenith"), "anchor" -> "ankor"
/// (near "ankh" -> "ank"), and double letters count once ("terra" -> "tera").
fn fold(letters: &str) -> Vec<char> {
    let s = letters
        .replace("ph", "f")
        .replace("ck", "k")
        .replace("ch", "k")
        .replace("kh", "k")
        .replace("qu", "kw")
        .replace('c', "k")
        .replace('z', "s")
        .replace('y', "i")
        .replace('x', "ks");
    let mut out: Vec<char> = Vec::with_capacity(s.len());
    for c in s.chars() {
        if out.last() != Some(&c) {
            out.push(c);
        }
    }
    out
}

/// The largest edit distance allowed when fuzzy-matching this n-gram (on its sound-alike
/// letters), or `None` when it should not be fuzzy-matched at all.
fn fuzzy_limit(
    gram: &[String],
    folded: &[char],
    is_stop: &dyn Fn(&str) -> bool,
    is_rare: &mut dyn FnMut(&str) -> bool,
) -> Option<usize> {
    let (first, last) = (gram.first()?, gram.last()?);
    if is_stop(last) {
        return None;
    }
    let len = folded.len();
    if gram.len() == 1 {
        // A single word is only "corrected" when the wiki hardly uses it.
        if len < 5 || is_stop(first) || !is_rare(first) {
            return None;
        }
        return Some(if len >= 10 { 2 } else { 1 });
    }
    // A misheard name can start with a short word ("her mees boots"), but never with an
    // article, a question word or a verb like "craft".
    if is_stop(first) && (first.len() > 3 || NEVER_NAME_START.contains(&first.as_str())) {
        return None;
    }
    if len < 8 {
        return None;
    }
    Some(if len >= 10 { 2 } else { 1 })
}

/// Optimal-string-alignment distance (edits plus swaps of neighbours), if it is at most `max`.
pub(crate) fn edit_distance_within(a: &[char], b: &[char], max: usize) -> Option<usize> {
    let (n, m) = (a.len(), b.len());
    if n.abs_diff(m) > max {
        return None;
    }
    let mut prev2 = vec![0usize; m + 1];
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut cur = vec![0usize; m + 1];
    for i in 1..=n {
        cur[0] = i;
        let mut row_min = i;
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(prev2[j - 2] + 1);
            }
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    (prev[m] <= max).then_some(prev[m])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{is_entity_stop_word, tokens};

    fn index() -> NameIndex {
        let mut idx = NameIndex::default();
        idx.add_page(1, "terraria", "Terra Blade");
        idx.add_page(2, "terraria", "Hermes Boots");
        idx.add_page(3, "terraria", "Eye of Cthulhu");
        idx.add_page(4, "terraria", "Moon Lord");
        idx.add_page(5, "terraria", "Plantera");
        idx.add_page(6, "terraria", "The Dungeon");
        idx.add_page(7, "terraria", "Guide (NPC)");
        idx.add_page(8, "terraria", "Guide:Walkthrough");
        idx.add_page(9, "terraria", "Night's Edge");
        idx.add_page(10, "terraria", "True Night's Edge");
        idx.add_page(11, "terraria", "Hellstone Bar");
        idx.add_page(12, "terraria", "Zenith");
        idx.add_page(13, "terraria", "Torch");
        idx.add_alias("EoC", 3, "terraria", "Eye of Cthulhu");
        idx.add_recipe_result("terraria", "Molten Fury");
        idx.add_recipe_result("terraria", "Terra Blade");
        idx
    }

    fn names(q: &str) -> Vec<String> {
        let toks = tokens(q);
        index()
            .find(&toks, &is_entity_stop_word, &mut |_| true, 3)
            .into_iter()
            .map(|m| m.target.name().to_owned())
            .collect()
    }

    #[test]
    fn exact_alias_and_variants() {
        assert_eq!(names("how do I craft the terra blade"), ["Terra Blade"]);
        assert_eq!(names("what does EoC drop"), ["Eye of Cthulhu"]);
        assert_eq!(names("where is the dungeon"), ["The Dungeon"]);
        assert_eq!(names("where is dungeon"), ["The Dungeon"]);
        assert_eq!(names("what does the guide do"), ["Guide (NPC)"]);
        assert_eq!(names("show me the walkthrough"), ["Guide:Walkthrough"]);
        assert_eq!(names("how do I craft molten fury"), ["Molten Fury"]);
    }

    /// Words the wiki hardly uses: misheard names. Everyday words ("fast", "vs") are not.
    const RARE: &[&str] = &[
        "mees",
        "golam",
        "sceletron",
        "zenyth",
        "zenath",
        "cthulu",
        "cultest",
        "hermies",
    ];

    fn names_in(idx: &NameIndex, q: &str) -> Vec<String> {
        idx.find(
            &tokens(q),
            &is_entity_stop_word,
            &mut |w| RARE.contains(&w),
            3,
        )
        .into_iter()
        .map(|m| m.target.name().to_owned())
        .collect()
    }

    /// Round 3, item 1: an everyday word after a name is not misheard into a longer name
    /// ("wall of flesh fast" is not Wall of Flesh Mask), while real mishearings still work.
    #[test]
    fn everyday_words_do_not_extend_names() {
        let mut idx = bigger_index();
        for (i, t) in [
            "Wall of Flesh",
            "Wall of Flesh Mask",
            "Skeletron Mask",
            "Eye of Cthulhu Mask",
            "Wizard",
            "Wizard Hat",
            "Living Wood",
            "Living Wood Chest",
            "Lunatic Cultist",
        ]
        .iter()
        .enumerate()
        {
            idx.add_page(300 + i as i64, "terraria", t);
        }
        // The full wiki has an alias "Wall" for its walls page.
        idx.add_page(399, "terraria", "Background walls");
        idx.add_alias("Wall", 399, "terraria", "Background walls");
        let first = |q: &str| names_in(&idx, q).first().cloned().unwrap_or_default();
        assert_eq!(
            first("how do I beat the wall of flesh fast"),
            "Wall of Flesh"
        );
        assert_eq!(first("how do i beat sceletron fast"), "Skeletron");
        assert_eq!(
            first("how do I summon the eye of cthulu fast"),
            "Eye of Cthulhu"
        );
        assert_eq!(first("how do I get wizard fast"), "Wizard");
        assert_eq!(first("how do I get living wood fast"), "Living Wood");
        // Real mishearings still match.
        assert_eq!(first("how do I beat the wall of flash"), "Wall of Flesh");
        assert_eq!(first("where do I get her mees boots"), "Hermes Boots");
        assert_eq!(
            first("how do i summon the lunatic cultest"),
            "Lunatic Cultist"
        );
    }

    /// Round 3, item 3: a sound-alike may join single-word exact matches it fully covers
    /// ("plant terra" is Plantera, not Plants and the "Terra may refer to" page).
    #[test]
    fn sound_alike_joins_single_words() {
        let mut idx = bigger_index();
        idx.mark_disambiguation([400]);
        idx.add_page(400, "terraria", "Terra");
        idx.add_page(401, "terraria", "Plants");
        idx.add_alias("Plant", 401, "terraria", "Plants");
        assert_eq!(names_in(&idx, "how do I beat plant terra"), ["Plantera"]);
        // An uncovered everyday word still keeps the exact name.
        assert_eq!(names_in(&idx, "Mechanic vs zenith"), ["Mechanic", "Zenith"]);
    }

    /// Round 3 sweep: a sound-alike may not join two names across an unrelated word
    /// ("zenith vs seed" is not Zenith (seed)); a page titled "The X" comes along after X.
    #[test]
    fn no_joins_across_unrelated_words_and_article_titles_kept() {
        let mut idx = bigger_index();
        idx.add_page(600, "terraria", "Seed");
        idx.add_page(601, "terraria", "Zenith (seed)");
        idx.add_page(602, "terraria", "Guide:Zenith");
        idx.add_page(603, "terraria", "Axes");
        idx.add_alias("Axe", 603, "terraria", "Axes");
        idx.add_page(604, "terraria", "The Axe");
        assert_eq!(names_in(&idx, "zenith vs seed"), ["Zenith", "Seed"]);
        assert_ne!(names_in(&idx, "guide vs zenith")[0], "Guide:Zenith");
        assert_eq!(
            names_in(&idx, "how do I get the axe fast"),
            ["Axes", "The Axe"]
        );
    }

    /// Round 3 sweep: "farming" is an activity, like "craft" or "beat"; it names no page and
    /// does not start a sound-alike ("farming arrows" is not Flaming Arrow).
    #[test]
    fn farming_is_an_activity_not_a_name() {
        let mut idx = bigger_index();
        idx.add_page(500, "terraria", "Guide:Farming resources");
        idx.add_alias("Farming", 500, "terraria", "Guide:Farming resources");
        idx.add_page(501, "terraria", "Arrows");
        idx.add_page(502, "terraria", "Flaming Arrow");
        idx.add_page(503, "terraria", "Star");
        idx.add_page(504, "terraria", "Fallen Star");
        idx.add_alias("Falling Star", 504, "terraria", "Fallen Star");
        assert_eq!(names_in(&idx, "farming arrows"), ["Arrows"]);
        assert_eq!(names_in(&idx, "farming star"), ["Star"]);
        assert_eq!(
            names_in(&idx, "where do I farm soles of flight"),
            ["Soul of Flight"]
        );
    }

    fn bigger_index() -> NameIndex {
        let mut idx = index();
        let titles = [
            "Soul of Flight",
            "Soul of Light",
            "Cluster Rocket I",
            "Cluster Rocket II",
            "Prince set",
            "Princess set",
            "Mechanic",
            "Mechanisms",
            "Boots",
            "Shield",
            "Brain of Cthulhu",
            "Cthulhu",
            "Golem",
            "Ankh Shield",
            "Skeletron",
        ];
        for (i, t) in titles.iter().enumerate() {
            idx.add_page(100 + i as i64, "terraria", t);
        }
        idx
    }

    /// Review round 2, item 1: a sound-alike never replaces a name written correctly.
    #[test]
    fn sound_alikes_do_not_replace_correct_names() {
        let idx = bigger_index();
        assert_eq!(
            names_in(&idx, "where do I get sole of flight"),
            ["Soul of Flight"]
        );
        assert_eq!(
            names_in(&idx, "where do I farm soles of flight"),
            ["Soul of Flight"]
        );
        assert_eq!(
            names_in(&idx, "cluster rocket i vs ii")[0],
            "Cluster Rocket I"
        );
        assert_eq!(
            names_in(&idx, "prince set vs princess set"),
            ["Prince set", "Princess set"]
        );
        assert_eq!(names_in(&idx, "Mechanic vs zenith"), ["Mechanic", "Zenith"]);
        assert_eq!(
            names_in(&idx, "Soul of Flight vs zenith"),
            ["Soul of Flight", "Zenith"]
        );
    }

    /// Misheard names from the first review, with short exact names ("Boots", "Shield")
    /// present that the sound-alike contains.
    #[test]
    fn misheard_names_by_sound() {
        let idx = bigger_index();
        let first = |q: &str| names_in(&idx, q).first().cloned().unwrap_or_default();
        assert_eq!(first("where do I get her mees boots"), "Hermes Boots");
        assert_eq!(first("how do i beat golam"), "Golem");
        assert_eq!(first("where do I find the terror blade"), "Terra Blade");
        assert_eq!(first("how do i craft an anchor shield"), "Ankh Shield");
        assert_eq!(first("how do i beat sceletron"), "Skeletron");
        assert_eq!(first("how do i craft a zenyth"), "Zenith");
        assert_eq!(
            names_in(&idx, "how do I beat the brain of the cthulhu"),
            ["Brain of Cthulhu"]
        );
    }

    /// A sound-alike ending on a word of its own name may replace a different exact name
    /// ("Anchor" in "anchor shield"); small words are skipped only inside a name.
    #[test]
    fn anchored_sound_alikes_and_inner_small_words() {
        let mut idx = bigger_index();
        idx.add_page(200, "terraria", "Anchor");
        idx.add_page(201, "terraria", "Shields");
        idx.add_page(202, "terraria", "Magic Mirrors");
        idx.add_alias("Magic Mirror", 202, "terraria", "Magic Mirrors");
        idx.add_page(203, "terraria", "Alternative crafting ingredients");
        idx.add_alias(
            "Any Magic Mirror",
            203,
            "terraria",
            "Alternative crafting ingredients",
        );
        assert_eq!(
            names_in(&idx, "how do i craft an anchor shield")[0],
            "Ankh Shield"
        );
        assert_eq!(
            names_in(&idx, "where do I get a magic mirror"),
            ["Magic Mirrors"]
        );
        // Still no swap when the extra word is not part of the sound-alike's name.
        assert_eq!(names_in(&idx, "anchor vs zenith"), ["Anchor", "Zenith"]);
    }

    #[test]
    fn real_pages_rank_above_disambiguation_pages() {
        let mut idx = NameIndex::default();
        idx.mark_disambiguation([2]);
        idx.add_page(1, "terraria", "Guide (NPC)");
        idx.add_page(2, "terraria", "Guide");
        idx.add_alias("Guide", 1, "terraria", "Guide (NPC)");
        assert_eq!(names_in(&idx, "what does the guide do"), ["Guide (NPC)"]);
    }

    #[test]
    fn a_leading_article_does_not_make_a_match_longer() {
        let mut idx = index();
        idx.add_page(20, "terraria", "The Eye of Cthulhu");
        let toks = tokens("how do I summon the eye of cthulhu");
        let found = idx.find(&toks, &is_entity_stop_word, &mut |_| true, 3);
        assert_eq!(found[0].target.name(), "Eye of Cthulhu");
        // The page titled with the article still comes along, second.
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].target.name(), "The Eye of Cthulhu");
    }

    #[test]
    fn longest_match_wins() {
        assert_eq!(
            names("how do I craft true night's edge"),
            ["True Night's Edge"]
        );
        assert_eq!(
            names("can I craft the zenith with a terra blade"),
            ["Zenith", "Terra Blade"]
        );
    }

    #[test]
    fn misheard_names() {
        assert_eq!(names("how do i craft the terrablade"), ["Terra Blade"]);
        assert_eq!(names("how do I beat the moonlord"), ["Moon Lord"]);
        assert_eq!(names("how do I beat plant era"), ["Plantera"]);
        assert_eq!(names("where do I find hermies boots"), ["Hermes Boots"]);
        assert_eq!(
            names("how do I summon the eye of cthulu"),
            ["Eye of Cthulhu"]
        );
        assert_eq!(names("how do i craft a zenath"), ["Zenith"]);
        assert_eq!(names("how do I make hellstone bars"), ["Hellstone Bar"]);
        assert_eq!(names("how do you craft torches"), ["Torch"]);
    }

    #[test]
    fn common_words_are_not_corrected() {
        let toks = tokens("how do i craft a zenath");
        let found = index().find(&toks, &is_entity_stop_word, &mut |_| false, 3);
        assert!(found.is_empty(), "{found:?}");
        assert!(names("what is the best weapon").is_empty());
    }

    #[test]
    fn edit_distance() {
        let c = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(edit_distance_within(&c("zenath"), &c("zenith"), 1), Some(1));
        assert_eq!(edit_distance_within(&c("hemres"), &c("hermes"), 1), Some(1));
        assert_eq!(edit_distance_within(&c("abc"), &c("xyz"), 2), None);
        assert_eq!(edit_distance_within(&c("same"), &c("same"), 0), Some(0));
    }
}
