//! Fuzzy matching for the command palette and quick open.
//!
//! Uses `nucleo-matcher`'s optimized matcher with per-query pattern caching
//! and reusable scratch buffers so repeated candidate scoring does not
//! allocate or re-parse the query. Matching is case-insensitive Unicode
//! subsequence matching with word-boundary and consecutive-match bonuses.

use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: i64,
    /// Character indices (not bytes) of matched characters in the candidate.
    pub positions: Vec<usize>,
}

/// Convert a candidate to a `Utf32Str`, reusing `buf` for non-ASCII text.
///
/// Unlike `Utf32Str::new`, this keeps every scalar character rather than only
/// the first character of each grapheme cluster, so indices stay character
/// indices compatible with [`FuzzyMatch::positions`] and [`highlight_runs`].
#[inline]
fn utf32_str<'a>(text: &'a str, buf: &'a mut Vec<char>) -> Utf32Str<'a> {
    if text.is_ascii() {
        Utf32Str::Ascii(text.as_bytes())
    } else {
        buf.clear();
        buf.extend(text.chars());
        Utf32Str::Unicode(&*buf)
    }
}

/// Reusable fuzzy-query matcher. Quick open scores up to tens of thousands of
/// candidate paths per keystroke, so the pattern, matcher scratch space and
/// UTF-32 conversion buffers are kept on the matcher and reused.
pub struct FuzzyMatcher {
    atom: Atom,
    matcher: Matcher,
    haystack_buf: Vec<char>,
    indices: Vec<u32>,
}

impl FuzzyMatcher {
    pub fn new(query: &str) -> Self {
        let atom = Atom::new(
            query,
            CaseMatching::Ignore,
            Normalization::Never,
            AtomKind::Fuzzy,
            false,
        );
        let mut config = Config::DEFAULT;
        config.prefer_prefix = true;
        Self {
            atom,
            matcher: Matcher::new(config),
            haystack_buf: Vec::new(),
            indices: Vec::new(),
        }
    }

    /// Score only; skips match-index reconstruction and position output.
    pub fn score(&mut self, candidate: &str) -> Option<i64> {
        let Self {
            atom,
            matcher,
            haystack_buf,
            ..
        } = self;
        let haystack = utf32_str(candidate, haystack_buf);
        atom.score(haystack, matcher).map(i64::from)
    }

    pub fn match_candidate(&mut self, candidate: &str) -> Option<FuzzyMatch> {
        let Self {
            atom,
            matcher,
            haystack_buf,
            indices,
        } = self;
        haystack_buf.clear();
        indices.clear();
        let haystack = utf32_str(candidate, haystack_buf);
        let score = atom.indices(haystack, matcher, indices)?;
        Some(FuzzyMatch {
            score: i64::from(score),
            positions: indices.iter().map(|&idx| idx as usize).collect(),
        })
    }
}

impl std::fmt::Debug for FuzzyMatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FuzzyMatcher")
            .field("query", &self.atom.needle_text())
            .finish()
    }
}

/// Scores `query` against `candidate`. Returns `None` unless every char of
/// `query` appears in order in `candidate` (case-insensitive).
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    let mut matcher = FuzzyMatcher::new(query);
    matcher.match_candidate(candidate)
}

/// Split `text` into runs of (text, matched) for highlighting, using
/// character-index positions from [`FuzzyMatch::positions`].
pub fn highlight_runs(text: &str, positions: &[usize]) -> Vec<(String, bool)> {
    let mut runs: Vec<(String, bool)> = Vec::new();
    let mut pos_iter = positions.iter().peekable();
    for (i, ch) in text.chars().enumerate() {
        let matched = pos_iter.peek().is_some_and(|&&p| p == i);
        if matched {
            pos_iter.next();
        }
        match runs.last_mut() {
            Some((s, m)) if *m == matched => s.push(ch),
            _ => runs.push((ch.to_string(), matched)),
        }
    }
    runs
}

/// Filter and rank candidates with a fuzzy query, preserving input order on
/// score ties.
pub fn rank<'a, T>(
    query: &str,
    items: impl IntoIterator<Item = (&'a str, T)>,
) -> Vec<(T, FuzzyMatch)> {
    let mut matcher = FuzzyMatcher::new(query);
    let mut out: Vec<(T, FuzzyMatch)> = Vec::new();
    for (text, value) in items {
        if let Some(m) = matcher.match_candidate(text) {
            out.push((value, m));
        }
    }
    out.sort_by(|a, b| b.1.score.cmp(&a.1.score));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_subsequence_case_insensitive() {
        let m = fuzzy_match("cp", "Command Palette").unwrap();
        assert_eq!(m.positions, vec![0, 8]);
        assert!(fuzzy_match("xyz", "Command Palette").is_none());
    }

    #[test]
    fn prefers_word_boundary_and_consecutive() {
        let a = fuzzy_match("sr", "src/editor.rs").unwrap();
        let b = fuzzy_match("sr", "scattered_random").unwrap();
        assert!(a.score > b.score);
    }

    #[test]
    fn highlight_runs_splits_on_matches() {
        let m = fuzzy_match("ed", "editor").unwrap();
        let runs = highlight_runs("editor", &m.positions);
        assert_eq!(
            runs,
            vec![("ed".to_string(), true), ("itor".to_string(), false)]
        );
    }

    #[test]
    fn ranking_orders_best_first() {
        let items = vec![("zzz main.rs", 1), ("main.rs", 2), ("domain.rs", 3)];
        let ranked = rank("main", items);
        assert_eq!(ranked[0].0, 2);
    }

    #[test]
    fn unicode_case_insensitive_and_large_candidates_match() {
        assert_eq!(fuzzy_match("É", "café").unwrap().positions, vec![3]);
        assert_eq!(fuzzy_match("é", "CAFÉ").unwrap().positions, vec![3]);
        assert!(fuzzy_match("ω", "ΑΒΩ").is_some());

        let mut candidate = "é".repeat(5000);
        candidate.push('x');
        let m = fuzzy_match("éx", &candidate).unwrap();
        assert_eq!(m.positions.len(), 2);
        assert_eq!(m.positions[1], candidate.chars().count() - 1);
        assert!(fuzzy_match("éz", &candidate).is_none());

        let mut long = "a".repeat(10_000);
        long.push_str("XYZ");
        let m = fuzzy_match("xyz", &long).unwrap();
        assert_eq!(
            m.positions,
            vec![
                long.chars().count() - 3,
                long.chars().count() - 2,
                long.chars().count() - 1,
            ]
        );
    }

    #[test]
    fn score_and_positions_agree_and_fast_path_matches_unicode() {
        let mut matcher = FuzzyMatcher::new("main");
        for candidate in ["src/main.rs", "domain.rs", "zzz main.rs", "MAIN.rs"] {
            let scored = matcher.score(candidate);
            let matched = matcher.match_candidate(candidate);
            assert_eq!(scored, matched.as_ref().map(|m| m.score));
            assert_eq!(
                matched,
                fuzzy_match("main", candidate),
                "candidate {candidate}"
            );
        }
        let unicode = fuzzy_match("é", "café").unwrap();
        assert_eq!(unicode.positions, vec![3]);
        assert_eq!(fuzzy_match("é", "cafe"), None);
    }
}
