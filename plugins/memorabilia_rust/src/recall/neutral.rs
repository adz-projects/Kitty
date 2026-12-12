//! A fixed reference for centred cosine: the mean embedding of plain,
//! evenly spread everyday statements (`data/neutral_reference.txt`), as an
//! alternative to centring on the user's own store. Centring on the user's
//! mean cancels whatever the store is mostly about, which for a specialist is
//! their own field (MEMORABILIA_RELEVANCE_PLAN.md, F2–F3); a neutral mean
//! removes only what all English text shares.

/// The reference statements, one per line (`#` lines are comments).
pub const NEUTRAL_REFERENCE: &str = include_str!("../../data/neutral_reference.txt");

/// Bump when the reference set changes, so a mean cached from the old set
/// is recomputed rather than reused.
pub const NEUTRAL_REFERENCE_VERSION: u32 = 1;

/// The statements of [`NEUTRAL_REFERENCE`], comments and blanks skipped.
pub fn neutral_sentences() -> Vec<&'static str> {
    NEUTRAL_REFERENCE
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_set_is_large_and_free_of_comments() {
        let s = neutral_sentences();
        assert!(s.len() >= 64, "{}", s.len());
        assert!(s.iter().all(|l| !l.starts_with('#')));
        let distinct: std::collections::HashSet<_> = s.iter().collect();
        assert_eq!(distinct.len(), s.len(), "no duplicates");
    }
}
