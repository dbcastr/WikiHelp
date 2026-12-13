//! The hand-picked Whisper vocabulary in `vocabulary.txt`, compiled into the crate.
//!
//! The names become Whisper "prompt tokens": text the decoder treats as already said, which
//! biases it toward these spellings. The prompt is tokenized once when the model loads and
//! passed with `FullParams::set_tokens` (not `set_initial_prompt`, which leaks a C string on
//! every call in whisper-rs 0.16).

/// The raw file.
pub const FILE: &str = include_str!("../vocabulary.txt");

/// whisper.cpp keeps at most `n_text_ctx / 2 = 224` tokens of prompt and spends one on the
/// `<|prev|>` marker; anything longer loses its first tokens.
pub const MAX_PROMPT_TOKENS: usize = 223;

/// The names in file order, without comments and blank lines.
pub fn names() -> Vec<&'static str> {
    FILE.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// The prompt text given to Whisper: the names joined with ", ".
pub fn prompt_text() -> String {
    names().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_clean_and_unique() {
        let names = names();
        assert!(names.len() >= 20, "{} names", names.len());
        let mut seen = std::collections::HashSet::new();
        for name in &names {
            assert!(!name.contains(','), "{name}: commas separate names");
            assert!(
                seen.insert(wikihelp_core::normalize_name(name)),
                "{name} listed twice"
            );
        }
        assert!(prompt_text().starts_with("Eye of Cthulhu, Brain of Cthulhu"));
    }
}
