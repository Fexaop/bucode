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

/// Scores `query` against `candidate`. Returns `None` unless every char of
/// `query` appears in order in `candidate` (case-insensitive).
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    let q: Vec<char> = query.chars().collect();
    if q.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            positions: Vec::new(),
        });
    }
    let c: Vec<char> = candidate.chars().collect();
    let ql: Vec<char> = q.iter().map(|ch| ch.to_ascii_lowercase()).collect();
    let cl: Vec<char> = c.iter().map(|ch| ch.to_ascii_lowercase()).collect();

    // Greedy forward match first; if it fails, no subsequence exists.
    if !subsequence(&ql, &cl) {
        return None;
    }

    // Backtracking greedy from the right to tighten the match, then score.
    // For simplicity and good quality, do a small dynamic-programming pass
    // maximizing the score (candidates are short).
    let n = ql.len();
    let m = cl.len();
    if n > m {
        return None;
    }
    // dp[j] = best (score, positions) matching query[..i] ending exactly at cl[j]
    // We keep parent pointers for reconstruction.
    let mut prev_scores: Vec<i64> = vec![i64::MIN / 4; m];
    let mut parents: Vec<Vec<i32>> = vec![vec![-1; m]; n];
    for j in 0..m {
        if cl[j] == ql[0] {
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
        let mut cur_scores: Vec<i64> = vec![i64::MIN / 4; m];
        for j in 0..m {
            if cl[j] != ql[i] {
                continue;
            }
            let mut best = i64::MIN / 4;
            let mut best_k: i32 = -1;
            for k in 0..j {
                if prev_scores[k] <= i64::MIN / 8 {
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
            parents[i][j] = best_k;
        }
        prev_scores = cur_scores;
    }
    let mut best_j: i32 = -1;
    let mut best_score = i64::MIN / 4;
    for j in 0..m {
        if prev_scores[j] > best_score {
            best_score = prev_scores[j];
            best_j = j as i32;
        }
    }
    if best_j < 0 {
        return None;
    }
    // prefer shorter candidates slightly
    best_score -= (m as i64).min(40) / 4;
    let mut positions = vec![0usize; n];
    let mut j = best_j;
    for i in (0..n).rev() {
        positions[i] = j as usize;
        j = parents[i][j as usize];
    }
    Some(FuzzyMatch {
        score: best_score,
        positions,
    })
}

fn subsequence(ql: &[char], cl: &[char]) -> bool {
    let mut qi = 0;
    for &ch in cl {
        if qi < ql.len() && ch == ql[qi] {
            qi += 1;
        }
    }
    qi == ql.len()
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
    let mut out: Vec<(T, FuzzyMatch)> = Vec::new();
    for (text, value) in items {
        if let Some(m) = fuzzy_match(query, text) {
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
}
