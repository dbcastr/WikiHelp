//! Question text helpers: tokens, stop words, question kinds, follow-up cues and cache keys.
//!
//! Everything works on [`normalize_name`] tokens, the same normalization `ingest` used for the
//! `*_norm` columns, so "Night's Edge?" and "nights edge" look the same here.

use wikihelp_core::{QuestionKind, Stage, normalize_name};

/// Splits text into normalized tokens: lower-case words, no punctuation, no apostrophes.
pub fn tokens(text: &str) -> Vec<String> {
    normalize_name(text)
        .split(' ')
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Words that never carry the topic of a question. Not used as search terms.
const FUNCTION_WORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "am", "an", "and", "any", "anything", "are",
    "as", "at", "be", "been", "before", "but", "by", "can", "cant", "could", "did", "do", "does",
    "doing", "dont", "for", "from", "get", "gets", "getting", "got", "had", "has", "have", "he",
    "her", "here", "hey", "him", "his", "how", "hows", "i", "id", "if", "im", "in", "into", "is",
    "it", "its", "ive", "just", "know", "let", "lets", "like", "many", "me", "might", "more",
    "most", "much", "my", "need", "needs", "next", "no", "not", "now", "of", "ok", "okay", "on",
    "one", "or", "our", "please", "really", "she", "should", "so", "some", "tell", "than", "that",
    "thats", "the", "their", "them", "then", "there", "theres", "these", "they", "thing", "things",
    "this", "those", "to", "too", "uh", "um", "up", "us", "very", "want", "was", "way", "we",
    "well", "were", "what", "whats", "when", "where", "wheres", "which", "while", "who", "whos",
    "why", "will", "with", "would", "yeah", "yes", "you", "your",
];

/// Generic game words that are not names on their own: an entity match made only of these
/// (plus function words) is ignored, so "best weapon" does not pull in a "Weapons" page.
const GENERIC_WORDS: &[&str] = &[
    "beat",
    "beaten",
    "beating",
    "best",
    "better",
    "boss",
    "bosses",
    "buy",
    "craft",
    "crafted",
    "crafting",
    "damage",
    "defeat",
    "defeated",
    "done",
    "drop",
    "dropped",
    "drops",
    "early",
    "farm",
    "farmed",
    "farming",
    "fight",
    "fighting",
    "find",
    "first",
    "found",
    "game",
    "gear",
    "good",
    "help",
    "ingredient",
    "ingredients",
    "item",
    "items",
    "kill",
    "killed",
    "killing",
    "last",
    "late",
    "make",
    "made",
    "makes",
    "making",
    "play",
    "prepare",
    "recipe",
    "recipes",
    "sell",
    "sold",
    "spawn",
    "start",
    "station",
    "strategy",
    "stuck",
    "summon",
    "tips",
    "use",
    "used",
    "uses",
    "using",
    "weapon",
    "weapons",
    "world",
    "worth",
    "buys",
];

/// True for words that never carry a topic ("the", "how", "it", ...).
pub fn is_function_word(token: &str) -> bool {
    FUNCTION_WORDS.contains(&token)
}

/// The word without a common inflection ("sells" -> "sell", "summoning" -> "summon"), when
/// at least four letters remain.
fn stems(token: &str) -> impl Iterator<Item = &str> {
    ["ing", "ed", "es", "s"]
        .into_iter()
        .filter_map(move |suffix| token.strip_suffix(suffix))
        .filter(|stem| stem.len() >= 4)
}

/// True for words that cannot be an entity name on their own, in any inflection: "sells" is
/// as generic as "sell", so it never matches the alias "Sell".
pub fn is_entity_stop_word(token: &str) -> bool {
    let generic = |t: &str| is_function_word(t) || GENERIC_WORDS.contains(&t);
    generic(token) || stems(token).any(generic)
}

/// Search terms of a question: tokens that are not function words, in order, without repeats.
pub fn search_terms(tokens: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tokens {
        if t.len() >= 2 && !is_function_word(t) && !out.contains(t) {
            out.push(t.clone());
        }
    }
    out.truncate(10);
    out
}

const WHAT_NEXT_PHRASES: &[&str] = &[
    "what next",
    "whats next",
    "what now",
    "whats now",
    "now what",
    "what should i do",
    "what do i do now",
    "what do i do next",
    "what to do next",
    "what to do now",
    "what can i do now",
    "what comes next",
    "what is next",
    "where should i go next",
    "where do i go next",
    "where to go next",
    "what should i work on",
    "what should i focus on",
    "what should i fight",
    "what boss should",
    "which boss should",
    "what boss next",
    "which boss next",
    "next boss",
    "next step",
    "next steps",
    "im stuck",
    "i am stuck",
    "what do i do after",
];

/// "What should I do ..." phrases that ask about one thing rather than about progress.
const WHAT_NEXT_EXCLUDE: &[&str] = &[
    "what should i do to",
    "what should i do about",
    "what should i do if",
];

/// Words that tie a "what should I ..." question to one thing ("what should I fight the Moon
/// Lord with?"), so it is not about progress.
const WHAT_NEXT_EXCLUDE_WORDS: &[&str] = &["with", "against", "using"];

/// "Stuck" followed by one of these is about one thing ("I'm stuck on the Wall of Flesh").
const STUCK_ON: &[&str] = &["on", "at", "against", "with", "in", "by"];

const RECIPE_WORDS: &[&str] = &[
    "craft",
    "crafts",
    "crafting",
    "crafted",
    "craftable",
    "recipe",
    "recipes",
    "ingredient",
    "ingredients",
    "make",
    "makes",
    "making",
    "smelt",
    "smelts",
    "smelting",
    "smelted",
    "station",
];

const RECIPE_PHRASES: &[&str] = &["made from", "made of", "made with", "is made", "are made"];

/// "Make" asks for a recipe only if the thing has one: "make a bed" does, "make an arena" or
/// "make the Nurse move in" do not.
const WEAK_RECIPE_WORDS: &[&str] = &["make", "makes", "making"];

const GUIDE_WORDS: &[&str] = &[
    "beat",
    "beating",
    "defeat",
    "defeating",
    "kill",
    "killing",
    "fight",
    "fighting",
    "prepare",
    "preparing",
    "prep",
    "ready",
    "strategy",
    "strategies",
    "tips",
    "tip",
    "cheese",
    "arena",
    "gear",
    "loadout",
    "setup",
    "survive",
    "dodge",
    "against",
    "stuck",
];

const FACT_WORDS: &[&str] = &[
    "where",
    "wheres",
    "find",
    "found",
    "obtain",
    "obtained",
    "drop",
    "drops",
    "dropped",
    "loot",
    "sell",
    "sells",
    "sold",
    "buy",
    "buys",
    "cost",
    "costs",
    "price",
    "summon",
    "summons",
    "summoning",
    "spawn",
    "spawns",
    "spawned",
    "damage",
    "location",
    "located",
    "chance",
    "stats",
    "worth",
    "value",
    "live",
    "lives",
    "mine",
    "dig",
    "farm",
    "farming",
    "who",
    "whos",
    "require",
    "requires",
    "needed",
];

const QUESTION_STARTERS: &[&str] = &[
    "what", "whats", "where", "wheres", "how", "hows", "who", "whos", "which", "when", "why", "is",
    "are", "can", "could", "do", "does", "did", "should", "would", "will", "any",
];

/// First words of a statement about the player ("I just beat Skeletron").
const STATEMENT_STARTERS: &[&str] = &[
    "i", "im", "ive", "id", "we", "weve", "just", "finally", "got",
];

/// Words that say how far the player has got.
const PROGRESS_WORDS: &[&str] = &[
    "beat",
    "beaten",
    "killed",
    "defeated",
    "downed",
    "finished",
    "cleared",
    "done",
    "reached",
    "entered",
    "started",
    "starting",
    "hardmode",
    "prehardmode",
    "post",
    "pre",
    "just",
    "new",
    "fresh",
    "beginning",
];

/// Words in a statement that turn it into a request for help instead of a progress report.
const HELP_WORDS: &[&str] = &["help", "need", "want", "how", "tips", "tip"];

/// A question's kind, and whether a word specific to that kind decided it. Follow-ups without
/// such a word ("what about the Moon Lord?") take the kind of the question before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classified {
    pub kind: QuestionKind,
    pub specific: bool,
    /// The text reads as a question (question mark or a question word first).
    pub is_question: bool,
    /// Only "make" made this a recipe question. It stays one only if retrieval finds a recipe
    /// for the thing named; otherwise [`Classified::without_make`] gives the kind.
    pub weak_recipe: bool,
    fallback: (QuestionKind, bool),
}

impl Classified {
    /// The classification once retrieval has looked for recipes: a weak recipe question
    /// without a recipe becomes what it would be without the word "make".
    pub fn resolve(self, recipe_found: bool) -> Classified {
        if self.weak_recipe && !recipe_found {
            self.without_make()
        } else {
            Classified {
                weak_recipe: false,
                ..self
            }
        }
    }

    /// The classification ignoring "make" ("how do I make money" is a fact question).
    pub fn without_make(self) -> Classified {
        Classified {
            kind: self.fallback.0,
            specific: self.fallback.1,
            weak_recipe: false,
            ..self
        }
    }
}

/// What kind of question this is; decides the answer length (see [`QuestionKind`]). "Make"
/// questions count as recipe questions here; see [`Classified::resolve`].
pub fn classify(question: &str) -> QuestionKind {
    classify_detail(question).kind
}

/// [`classify`] with the details the answerer needs for follow-ups.
pub fn classify_detail(question: &str) -> Classified {
    let toks = tokens(question);
    let is_question = question.contains('?')
        || toks
            .first()
            .is_some_and(|t| QUESTION_STARTERS.contains(&t.as_str()));
    let (kind, specific) = classify_tokens(&toks, is_question, true);
    let padded = format!(" {} ", toks.join(" "));
    let strong_recipe = toks
        .iter()
        .any(|t| RECIPE_WORDS.contains(&t.as_str()) && !WEAK_RECIPE_WORDS.contains(&t.as_str()))
        || RECIPE_PHRASES
            .iter()
            .any(|p| padded.contains(&format!(" {p} ")));
    let weak_recipe = kind == QuestionKind::Recipe && !strong_recipe;
    let fallback = if weak_recipe {
        classify_tokens(&toks, is_question, false)
    } else {
        (kind, specific)
    };
    Classified {
        kind,
        specific,
        is_question,
        weak_recipe,
        fallback,
    }
}

fn classify_tokens(toks: &[String], is_question: bool, count_make: bool) -> (QuestionKind, bool) {
    let padded = format!(" {} ", toks.join(" "));
    let phrase = |p: &str| padded.contains(&format!(" {p} "));
    let any_word = |list: &[&str]| toks.iter().any(|t| list.contains(&t.as_str()));
    let stuck_on = toks
        .windows(2)
        .any(|w| w[0] == "stuck" && STUCK_ON.contains(&w[1].as_str()));

    if WHAT_NEXT_PHRASES.iter().any(|p| phrase(p))
        && !WHAT_NEXT_EXCLUDE.iter().any(|p| phrase(p))
        && !any_word(WHAT_NEXT_EXCLUDE_WORDS)
        && !stuck_on
    {
        return (QuestionKind::WhatNext, true);
    }
    let statement = !is_question
        && toks
            .first()
            .is_some_and(|t| STATEMENT_STARTERS.contains(&t.as_str()))
        && any_word(PROGRESS_WORDS)
        && !any_word(HELP_WORDS);
    if statement {
        return (QuestionKind::Other, true);
    }
    let recipe_word = toks.iter().any(|t| {
        RECIPE_WORDS.contains(&t.as_str())
            && (count_make || !WEAK_RECIPE_WORDS.contains(&t.as_str()))
    });
    if recipe_word || RECIPE_PHRASES.iter().any(|p| phrase(p)) {
        return (QuestionKind::Recipe, true);
    }
    if any_word(GUIDE_WORDS) {
        return (QuestionKind::Guide, true);
    }
    if any_word(FACT_WORDS) {
        return (QuestionKind::Fact, true);
    }
    if is_question {
        return (QuestionKind::Fact, false);
    }
    (QuestionKind::Other, false)
}

/// Words that ask about game versions, so "History" (patch notes) sections are worth reading.
const CHANGE_WORDS: &[&str] = &[
    "history",
    "version",
    "versions",
    "patch",
    "patches",
    "update",
    "updates",
    "updated",
    "change",
    "changes",
    "changed",
    "changelog",
    "nerf",
    "nerfed",
    "buff",
    "buffed",
    "added",
    "removed",
];

/// True when the question asks about versions or changes ("when was the Zenith nerfed?").
pub fn asks_about_changes(tokens: &[String]) -> bool {
    tokens.iter().any(|t| CHANGE_WORDS.contains(&t.as_str()))
}

/// Words a plain acknowledgement is made of ("thanks", "ok cool", "got it, thank you").
const ACK_WORDS: &[&str] = &[
    "thanks",
    "thank",
    "thx",
    "ty",
    "tysm",
    "cheers",
    "ok",
    "okay",
    "k",
    "kk",
    "cool",
    "nice",
    "great",
    "awesome",
    "perfect",
    "alright",
    "gotcha",
    "sweet",
    "appreciate",
    "appreciated",
    "understood",
    "noted",
];
const ACK_FILLER: &[&str] = &[
    "you", "so", "much", "very", "a", "lot", "got", "it", "that", "helps", "helped", "man", "dude",
    "again", "for", "the", "help", "info", "and", "oh", "ah", "yeah", "yep", "yes", "sounds",
    "good", "makes", "sense", "will", "do", "i", "see", "um", "uh",
];

/// True for a plain acknowledgement that needs no answer from the wiki: "thanks", "ok cool",
/// "got it". Questions never count, even short ones.
pub fn is_acknowledgement(question: &str) -> bool {
    if question.contains('?') {
        return false;
    }
    let toks = tokens(question);
    let padded = format!(" {} ", toks.join(" "));
    let core = toks.iter().any(|t| ACK_WORDS.contains(&t.as_str()))
        || [" got it ", " makes sense ", " sounds good ", " i see "]
            .iter()
            .any(|p| padded.contains(p));
    !toks.is_empty()
        && toks.len() <= 8
        && core
        && toks
            .iter()
            .all(|t| ACK_WORDS.contains(&t.as_str()) || ACK_FILLER.contains(&t.as_str()))
}

/// True when the text says something about the player's progress ("in hardmode", "just beat").
pub fn mentions_progress(question: &str) -> bool {
    tokens(question)
        .iter()
        .any(|t| PROGRESS_WORDS.contains(&t.as_str()))
}

const CONTINUATION_STARTS: &[&str] = &[
    "and",
    "what about",
    "how about",
    "also",
    "but",
    "then",
    "or",
    "ok and",
    "okay and",
    "what else",
    "anything else",
    "where else",
    "how else",
    "same for",
];

const REFERENCE_WORDS: &[&str] = &[
    "it", "its", "that", "thats", "this", "those", "these", "them", "they", "there", "theres",
    "he", "she", "him", "her", "his", "one", "ones", "same",
];

/// References that point back even when the question names something else too.
const STRONG_REFERENCE_WORDS: &[&str] = &[
    "it", "its", "them", "they", "he", "she", "him", "her", "his",
];

/// Generic nouns that, after "the" / "these" / "those", point back at the previous answer
/// when the question names nothing: "where do I find the ingredients?".
const GENERIC_REFERENCE_NOUNS: &[&str] = &[
    "ingredients",
    "ingredient",
    "materials",
    "material",
    "station",
    "stations",
    "drops",
    "drop",
    "loot",
    "recipe",
    "recipes",
    "boss",
    "item",
    "items",
    "parts",
    "components",
    "pieces",
    "armor",
    "weapon",
    "accessory",
    "npc",
    "biome",
    "event",
    "enemy",
    "set",
    "requirements",
    "stats",
    "ore",
    "bar",
    "bars",
];

/// How a question relates to the previous exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FollowUp {
    /// It continues the previous exchange: recent exchanges go to Claude and the answer is
    /// not cached.
    pub is: bool,
    /// Retrieval also looks up the previous exchange's topic. Off when the question names its
    /// own page, unless it starts like a continuation ("what about the Moon Lord?").
    pub add_topic: bool,
    /// The question names its own page but also says "it" / "them" ("can I craft it with
    /// hellstone bars?"): one excerpt about the previous topic (its lead or recipe) is added
    /// after the named page's, so "it" is covered too.
    pub topic_excerpt: bool,
}

/// Whether a question continues the previous exchange rather than standing alone.
///
/// `has_entity` says whether retrieval found a page named in the question itself. A follow-up:
/// - starts like a continuation ("and ...", "what about ..."), or
/// - names nothing and points back ("where do I find that?", "where do I find the
///   ingredients?") or is too short to stand alone ("how much damage?"), or
/// - names something but also says "it" / "them" ("can I craft it with hellstone bars?").
///
/// "What next" questions always stand alone.
pub fn follow_up(question: &str, classified: &Classified, has_entity: bool) -> FollowUp {
    if classified.kind == QuestionKind::WhatNext {
        return FollowUp::default();
    }
    let toks = tokens(question);
    let padded = format!(" {} ", toks.join(" "));
    let continuation = CONTINUATION_STARTS
        .iter()
        .any(|p| padded.starts_with(&format!(" {p} ")));
    let reference = toks.iter().any(|t| REFERENCE_WORDS.contains(&t.as_str()));
    let strong = toks
        .iter()
        .any(|t| STRONG_REFERENCE_WORDS.contains(&t.as_str()));
    let definite_generic = toks.windows(2).any(|w| {
        matches!(w[0].as_str(), "the" | "these" | "those")
            && GENERIC_REFERENCE_NOUNS.contains(&w[1].as_str())
    });
    let content = toks.iter().filter(|t| !is_function_word(t)).count();
    let is = continuation
        || (!has_entity && (reference || definite_generic || content <= 1))
        || (has_entity && strong);
    let add_topic = is && (!has_entity || continuation);
    FollowUp {
        is,
        add_topic,
        topic_excerpt: is && !add_topic && has_entity && strong,
    }
}

/// A word added to a follow-up's retrieval query when it inherits the previous question's kind,
/// so retrieval looks for the same kind of section ("what about the Moon Lord?" after a
/// "how do I beat" question).
pub fn kind_hint(kind: QuestionKind) -> &'static str {
    match kind {
        QuestionKind::Recipe => "craft",
        QuestionKind::Guide => "beat",
        QuestionKind::WhatNext => "what next",
        QuestionKind::Fact | QuestionKind::Other => "",
    }
}

/// The retrieval query for a follow-up: the question, an optional kind hint, and the topic of
/// the previous exchange (usually its page titles), e.g.
/// `"where do I find that? Hermes Boots"`.
pub fn follow_up_query(question: &str, hint: &str, topic: &str) -> String {
    [question.trim(), hint.trim(), topic.trim()]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Filler that does not change a question's meaning, dropped from cache keys.
const FILLER_WORDS: &[&str] = &[
    "a", "an", "the", "please", "um", "uh", "hey", "ok", "okay", "so", "well",
];

/// Cache key of a standalone question: normalized tokens without filler, so "How do I craft
/// the Terra Blade?" and "how do i craft terra blade" share an entry. Guide and "what next"
/// answers depend on the saved stage, so the stage is part of their key.
pub fn cache_key(question: &str, kind: QuestionKind, stage: Option<&Stage>) -> String {
    let words: Vec<String> = tokens(question)
        .into_iter()
        .filter(|t| !FILLER_WORDS.contains(&t.as_str()))
        .collect();
    let mut key = words.join(" ");
    if matches!(kind, QuestionKind::Guide | QuestionKind::WhatNext) {
        key.push('|');
        key.push_str(&stage.map(|s| normalize_name(&s.label)).unwrap_or_default());
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use QuestionKind::*;

    #[test]
    fn classifies_question_kinds() {
        let cases = [
            ("How do I craft the Zenith?", Recipe),
            ("what do I need to make a terra blade", Recipe),
            ("how do I smelt hellstone bars", Recipe),
            ("what is the zenith made from", Recipe),
            ("Where do I find Hermes Boots?", Fact),
            ("What drops the Broken Hero Sword?", Fact),
            ("how do I summon the eye of cthulhu", Fact),
            ("what is the moon lord", Fact),
            ("How do I beat the Eye of Cthulhu?", Guide),
            ("Tips for fighting Plantera", Guide),
            ("how do I prepare for the wall of flesh", Guide),
            ("What should I do next?", WhatNext),
            ("I just beat Skeletron, what now?", WhatNext),
            ("im stuck", WhatNext),
            ("what should I do with the broken hero sword", Fact),
            ("I just beat Skeletron", Other),
            ("I'm in hardmode now", Other),
            ("thanks", Other),
        ];
        for (q, kind) in cases {
            assert_eq!(classify(q), kind, "{q}");
        }
    }

    #[test]
    fn specific_words_decide_kind() {
        assert!(!classify_detail("what about the moon lord?").specific);
        assert!(classify_detail("where do I find that?").specific);
        assert!(classify_detail("and the station?").specific);
    }

    /// Item 4: questions about one thing are not "what next", and "make" alone is a recipe
    /// question only once a recipe is found.
    #[test]
    fn misleading_phrasings_keep_their_kind() {
        assert_eq!(classify("what should I fight the moon lord with?"), Guide);
        assert_eq!(classify("I'm stuck on the Wall of Flesh"), Guide);
        assert_eq!(classify("I'm stuck"), WhatNext);
        assert_eq!(classify("what should I fight next?"), WhatNext);

        let arena = classify_detail("how do I make an arena for the wall of flesh");
        assert_eq!(arena.kind, Recipe);
        assert!(arena.weak_recipe);
        assert_eq!(arena.resolve(false).kind, Guide);
        assert_eq!(arena.resolve(true).kind, Recipe);
        assert_eq!(
            classify_detail("how do I make money").resolve(false).kind,
            Fact
        );
        assert_eq!(
            classify_detail("how do I make the nurse move in")
                .resolve(false)
                .kind,
            Fact
        );
        let craft = classify_detail("how do I craft a bed");
        assert!(!craft.weak_recipe);
        assert_eq!(craft.resolve(false).kind, Recipe);
    }

    #[test]
    fn detects_follow_ups() {
        let follow = |q: &str, entity: bool| follow_up(q, &classify_detail(q), entity);
        assert!(follow("where do I find that?", false).is);
        assert!(follow("what does it drop", false).is);
        assert!(follow("and the station?", false).is);
        assert!(follow("what about the moon lord?", true).is);
        assert!(follow("can I craft it with hellstone bars?", true).is);
        assert!(follow("how much damage?", false).is);
        assert!(!follow("where do I find hermes boots", true).is);
        assert!(!follow("how do I beat the wall of flesh", true).is);
        assert!(!follow("what should I do next", false).is);
    }

    /// Item 1: a definite generic noun with no named page points back at the last answer.
    #[test]
    fn definite_generic_references_are_follow_ups() {
        let follow = |q: &str| follow_up(q, &classify_detail(q), false);
        assert!(follow("where do I find the ingredients?").is);
        assert!(follow("what is the station").is);
        assert!(follow("what are the drops").is);
        assert!(follow("where do I get those materials").is);
        assert!(!follow("what is the best armor for mages").is);
    }

    /// Item 3: standalone questions with their own page do not pull in the old topic.
    #[test]
    fn own_page_keeps_old_topic_out() {
        let follow = |q: &str, entity: bool| follow_up(q, &classify_detail(q), entity);
        assert!(!follow("So what drops the rod of discord?", true).is);
        let wof = follow("how do I beat the wall of flesh, it keeps killing me", true);
        assert!(wof.is);
        assert!(!wof.add_topic);
        let about = follow("what about the moon lord?", true);
        assert!(about.is && about.add_topic);
        let that = follow("where do I find that?", false);
        assert!(that.is && that.add_topic);
    }

    /// Item 9: plain acknowledgements.
    #[test]
    fn recognizes_acknowledgements() {
        for q in [
            "thanks",
            "Thank you!",
            "ok cool",
            "got it, thanks",
            "thx man",
            "perfect",
        ] {
            assert!(is_acknowledgement(q), "{q}");
        }
        for q in [
            "thanks, where do I find it?",
            "ok what about the moon lord",
            "good",
            "ok?",
        ] {
            assert!(!is_acknowledgement(q), "{q}");
        }
    }

    /// Item 2: inflected generic verbs are generic too.
    #[test]
    fn inflected_generic_words_are_stop_words() {
        for t in [
            "sells",
            "selling",
            "summons",
            "summoning",
            "summoned",
            "spawns",
            "kills",
        ] {
            assert!(is_entity_stop_word(t), "{t}");
        }
        for t in ["wire", "wings", "boots", "ores", "torches"] {
            assert!(!is_entity_stop_word(t), "{t}");
        }
    }

    #[test]
    fn change_questions() {
        assert!(asks_about_changes(&tokens("when was the zenith nerfed")));
        assert!(!asks_about_changes(&tokens("how do I craft the zenith")));
    }

    #[test]
    fn progress_mentions() {
        assert!(mentions_progress("I just beat Skeletron"));
        assert!(mentions_progress("what should I do in hardmode"));
        assert!(!mentions_progress("what should I do next"));
    }

    #[test]
    fn cache_keys_ignore_case_punctuation_and_filler() {
        let a = cache_key("How do I craft the Terra Blade?", Recipe, None);
        let b = cache_key("how do i craft terra blade", Recipe, None);
        assert_eq!(a, b);
        assert_ne!(a, cache_key("how do i craft zenith", Recipe, None));

        let stage = Stage {
            label: "Hardmode".into(),
        };
        assert_ne!(
            cache_key("what next", WhatNext, None),
            cache_key("what next", WhatNext, Some(&stage))
        );
        assert_eq!(
            cache_key("where is the dungeon", Fact, None),
            cache_key("where is the dungeon", Fact, Some(&stage))
        );
    }

    #[test]
    fn follow_up_query_joins_parts() {
        assert_eq!(
            follow_up_query("where do I find that?", "", "Hermes Boots"),
            "where do I find that? Hermes Boots"
        );
        assert_eq!(
            follow_up_query("what about the moon lord?", "beat", "Skeletron"),
            "what about the moon lord? beat Skeletron"
        );
    }

    #[test]
    fn search_terms_drop_function_words() {
        let t = tokens("Where do I find the Hermes Boots?");
        assert_eq!(search_terms(&t), vec!["find", "hermes", "boots"]);
    }
}
