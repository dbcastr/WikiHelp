/// Normalizes a page title, alias, item name or spoken phrase for matching.
///
/// Lower-cases, drops apostrophes, and turns every other run of non-alphanumeric characters
/// (spaces, underscores, hyphens, colons, punctuation) into a single space.
/// `ingest` stores this in every `*_norm` column and `answer` uses it on questions, so both
/// sides must call this function rather than their own version.
///
/// ```
/// use wikihelp_core::normalize_name;
/// assert_eq!(normalize_name("Mechanic's Glove"), "mechanics glove");
/// assert_eq!(normalize_name("Guide:Walkthrough"), "guide walkthrough");
/// assert_eq!(normalize_name("Terra_Blade"), "terra blade");
/// ```
pub fn normalize_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut gap = false;
    for c in s.chars() {
        if c.is_alphanumeric() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.extend(c.to_lowercase());
        } else if matches!(c, '\'' | '\u{2019}' | '\u{2018}') {
            // "Mechanic's" -> "mechanics": apostrophes join, they don't split.
        } else {
            gap = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::normalize_name;

    #[test]
    fn normalizes() {
        assert_eq!(normalize_name("Terra Blade"), "terra blade");
        assert_eq!(normalize_name("  Terra   Blade  "), "terra blade");
        assert_eq!(normalize_name("Terra_Blade"), "terra blade");
        assert_eq!(normalize_name("True Night's Edge"), "true nights edge");
        assert_eq!(
            normalize_name("True Night\u{2019}s Edge"),
            "true nights edge"
        );
        assert_eq!(normalize_name("Guide:Walkthrough"), "guide walkthrough");
        assert_eq!(normalize_name("Dr. Bones"), "dr bones");
        assert_eq!(normalize_name("Pre-Hardmode"), "pre hardmode");
        assert_eq!(normalize_name("Zenith!"), "zenith");
        assert_eq!(normalize_name(""), "");
        assert_eq!(normalize_name("?!"), "");
    }
}
