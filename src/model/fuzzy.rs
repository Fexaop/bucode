//! Fuzzy matching for the command palette and quick open.
//!
//! Subsequence matching with VS Code-like bonuses: consecutive matches,
//! matches at word boundaries and the start of the string, with penalties for
//! long gaps and unmatched leading characters.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: i64,
    /// Character indices (not bytes) of matched characters in the candidate.
    pub positions: Vec<usize>,
}

fn is_boundary(prev: Option<char>, cur: char) -> bool {
    match prev {
        None => true,
        Some(p) => {
            if matches!(p, '/' | '\\' | '_' | '-' | '.' | ' ' | ':' | '(') {
                true
            } else {
                // camelCase boundary
                p.is_lowercase() && cur.is_uppercase()
            }
        }
    }
}

#[inline]
fn is_boundary_ascii(prev: Option<u8>, cur: u8) -> bool {
    match prev {
        None => true,
        Some(p) => {
            matches!(p, b'/' | b'\\' | b'_' | b'-' | b'.' | b' ' | b':' | b'(')
                || (p.is_ascii_lowercase() && cur.is_ascii_uppercase())
        }
    }
}

const NEG: i64 = i64::MIN / 4;

/// Reusable fuzzy-query matcher. Quick open scores up to tens of thousands of
/// candidate paths per keystroke, so the common ASCII fast path keeps scratch
/// buffers on the matcher and avoids per-candidate char/DP allocations.
pub struct FuzzyMatcher {
    ascii_query: Option<Vec<u8>>,
    query_chars: Vec<char>,
    query_lower: Vec<char>,
    prev: Vec<i64>,
    cur: Vec<i64>,
    parents: Vec<i32>,
}

impl FuzzyMatcher {
    pub fn new(query: &str) -> Self {
        let ascii_query = query.is_ascii().then(|| {
            query
                .bytes()
                .map(|b| b.to_ascii_lowercase())
                .collect::<Vec<u8>>()
        });
        let query_chars: Vec<char> = query.chars().collect();
        let query_lower: Vec<char> = query_chars
            .iter()
            .map(|ch| ch.to_ascii_lowercase())
            .collect();
        Self {
            ascii_query,
            query_chars,
            query_lower,
            prev: Vec::new(),
            cur: Vec::new(),
            parents: Vec::new(),
        }
    }

    /// Score only; skips parent-pointer reconstruction and position output.
    pub fn score(&mut self, candidate: &str) -> Option<i64> {
        self.run(candidate, false).map(|(score, _)| score)
    }

    pub fn match_candidate(&mut self, candidate: &str) -> Option<FuzzyMatch> {
        let (score, positions) = self.run(candidate, true)?;
        Some(FuzzyMatch {
            score,
            positions: positions.unwrap_or_default(),
        })
    }

    fn run(&mut self, candidate: &str, want_positions: bool) -> Option<(i64, Option<Vec<usize>>)> {
        if let Some(ref q) = self.ascii_query {
            if candidate.is_ascii() && !q.is_empty() {
                return self.run_ascii(candidate, want_positions);
            }
        }
        self.run_unicode(candidate, want_positions)
    }

    fn run_ascii(
        &mut self,
        candidate: &str,
        want_positions: bool,
    ) -> Option<(i64, Option<Vec<usize>>)> {
        let q = self.ascii_query.as_deref()?;
        let c = candidate.as_bytes();
        let n = q.len();
        let m = c.len();
        if n > m {
            return None;
        }
        // Cheap subsequence rejection before touching the DP buffers.
        let mut qi = 0usize;
        for &b in c {
            if qi < n && b.to_ascii_lowercase() == q[qi] {
                qi += 1;
                if qi == n {
                    break;
                }
            }
        }
        if qi != n {
            return None;
        }

        self.prev.clear();
        self.prev.resize(m, NEG);
        self.cur.clear();
        self.cur.resize(m, NEG);
        if want_positions {
            self.parents.clear();
            self.parents.resize(n * m, -1);
        }

        let first = q[0];
        for (j, &byte) in c.iter().enumerate() {
            if byte.to_ascii_lowercase() != first {
                continue;
            }
            let mut score = 0i64;
            if is_boundary_ascii(j.checked_sub(1).map(|k| c[k]), byte) {
                score += 30;
            }
            if j == 0 {
                score += 40;
            }
            score -= (j as i64).min(10) * 2;
            self.prev[j] = score;
        }

        // Best prefix for indices <= j-13 where the gap penalty has already
        // saturated at 12 characters (12 * 3 = 36). Recent predecessors
        // (k in j-12..j) are scanned directly (at most 12 values).
        for i in 1..n {
            self.cur.fill(NEG);
            let qi_byte = q[i];
            let mut prefix_best = NEG;
            let mut prefix_idx: i32 = -1;
            for j in 0..m {
                // Fold index j-13 into the saturated prefix bucket.
                if j >= 13 {
                    let k = j - 13;
                    let candidate_score = self.prev[k] - 36;
                    if candidate_score > prefix_best {
                        prefix_best = candidate_score;
                        prefix_idx = k as i32;
                    }
                }
                if c[j].to_ascii_lowercase() != qi_byte || j == 0 {
                    continue;
                }
                let mut best = prefix_best;
                let mut best_k = prefix_idx;
                let lo = j.saturating_sub(12);
                for k in lo..j {
                    let prev = self.prev[k];
                    if prev <= NEG / 2 {
                        continue;
                    }
                    let gap = j - k - 1;
                    let score = if gap == 0 {
                        prev + 15
                    } else {
                        prev - (gap as i64) * 3
                    };
                    if score > best || (score == best && (best_k < 0 || (k as i32) < best_k)) {
                        best = score;
                        best_k = k as i32;
                    }
                }
                if best_k < 0 {
                    continue;
                }
                let mut score = best;
                if is_boundary_ascii(Some(c[j - 1]), c[j]) {
                    score += 25;
                }
                self.cur[j] = score;
                if want_positions {
                    self.parents[i * m + j] = best_k;
                }
            }
            std::mem::swap(&mut self.prev, &mut self.cur);
        }

        let mut best_j: i32 = -1;
        let mut best_score = NEG;
        for j in 0..m {
            if self.prev[j] > best_score {
                best_score = self.prev[j];
                best_j = j as i32;
            }
        }
        if best_j < 0 {
            return None;
        }
        best_score -= (m as i64).min(40) / 4;
        if !want_positions {
            return Some((best_score, None));
        }
        let mut positions = vec![0usize; n];
        let mut j = best_j;
        for i in (0..n).rev() {
            positions[i] = j as usize;
            if i > 0 {
                j = self.parents[i * m + j as usize];
            }
        }
        Some((best_score, Some(positions)))
    }

    fn run_unicode(
        &mut self,
        candidate: &str,
        want_positions: bool,
    ) -> Option<(i64, Option<Vec<usize>>)> {
        let q = &self.query_lower;
        if q.is_empty() {
            return Some((0, want_positions.then(Vec::new)));
        }
        let c: Vec<char> = candidate.chars().collect();
        let cl: Vec<char> = c.iter().map(|ch| ch.to_ascii_lowercase()).collect();
        let n = q.len();
        let m = c.len();
        if n > m {
            return None;
        }
        let mut qi = 0usize;
        for &ch in &cl {
            if qi < n && ch == q[qi] {
                qi += 1;
            }
        }
        if qi != n {
            return None;
        }

        let mut prev_scores: Vec<i64> = vec![NEG; m];
        let mut parents: Vec<Vec<i32>> = if want_positions {
            vec![vec![-1; m]; n]
        } else {
            Vec::new()
        };
        for j in 0..m {
            if cl[j] == q[0] {
                let mut s = 0i64;
                if is_boundary(if j == 0 { None } else { Some(c[j - 1]) }, c[j]) {
                    s += 30;
                }
                if j == 0 {
                    s += 40;
                }
                s -= (j as i64).min(10) * 2;
                prev_scores[j] = s;
            }
        }
        for i in 1..n {
            let mut cur_scores: Vec<i64> = vec![NEG; m];
            for j in 0..m {
                if cl[j] != q[i] {
                    continue;
                }
                let mut best = NEG;
                let mut best_k: i32 = -1;
                for k in 0..j {
                    if prev_scores[k] <= NEG / 2 {
                        continue;
                    }
                    let gap = j - k - 1;
                    let mut s = prev_scores[k];
                    if gap == 0 {
                        s += 15;
                    } else {
                        s -= (gap as i64).min(12) * 3;
                    }
                    if is_boundary(if j == 0 { None } else { Some(c[j - 1]) }, c[j]) {
                        s += 25;
                    }
                    if s > best {
                        best = s;
                        best_k = k as i32;
                    }
                }
                cur_scores[j] = best;
                if want_positions {
                    parents[i][j] = best_k;
                }
            }
            prev_scores = cur_scores;
        }
        let mut best_j: i32 = -1;
        let mut best_score = NEG;
        for j in 0..m {
            if prev_scores[j] > best_score {
                best_score = prev_scores[j];
                best_j = j as i32;
            }
        }
        if best_j < 0 {
            return None;
        }
        best_score -= (m as i64).min(40) / 4;
        if !want_positions {
            return Some((best_score, None));
        }
        let mut positions = vec![0usize; n];
        let mut j = best_j;
        for i in (0..n).rev() {
            positions[i] = j as usize;
            if i > 0 {
                j = parents[i][j as usize];
            }
        }
        Some((best_score, Some(positions)))
    }
}

impl std::fmt::Debug for FuzzyMatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FuzzyMatcher")
            .field("query_chars", &self.query_chars)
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
