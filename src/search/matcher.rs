use crate::search::query::QueryTerm;

/// Maximum fuzziness allowed during search (from strictest to broadest).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchMode {
    /// Only exact filename or exact stem match (`ptop`, `ptop.conf`).
    Exact,
    /// Exact + prefix + contiguous substring (`my_ptop`).
    Substring,
    /// Exact + prefix + substring + compact fuzzy subsequence (`minfil` -> `Min Fil.pdf`).
    Fuzzy,
    /// Full search including subword typo tolerance (`ngnix` -> `nginx.conf`).
    #[default]
    Typo,
}

impl MatchMode {
    pub const ALL: &'static [Self] = &[Self::Exact, Self::Substring, Self::Fuzzy, Self::Typo];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Exact => "Exact",
            Self::Substring => "Substring",
            Self::Fuzzy => "Fuzzy",
            Self::Typo => "Broad",
        }
    }

    pub const fn short_key(self) -> &'static str {
        match self {
            Self::Exact => "E",
            Self::Substring => "S",
            Self::Fuzzy => "F",
            Self::Typo => "B",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "exact" | "exakt" => Some(Self::Exact),
            "substring" | "sub" | "delstrang" | "delsträng" => Some(Self::Substring),
            "fuzzy" | "subseq" | "subsequence" => Some(Self::Fuzzy),
            "typo" | "broad" | "bred" | "all" => Some(Self::Typo),
            _ => None,
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::Exact => 0,
            Self::Substring => 1,
            Self::Fuzzy => 2,
            Self::Typo => 3,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Exact => Self::Substring,
            Self::Substring => Self::Fuzzy,
            Self::Fuzzy => Self::Typo,
            Self::Typo => Self::Exact,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::Exact => Self::Typo,
            Self::Substring => Self::Exact,
            Self::Fuzzy => Self::Substring,
            Self::Typo => Self::Fuzzy,
        }
    }
}

/// Kind of match achieved for a term against a candidate byte slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchKind {
    /// All letters in order, but spread out in the middle of words (`ngnix` in `config-unix.h`).
    Scattered,
    Typo,
    Subsequence,
    Substring,
    Prefix,
    ExactStem,
    Exact,
}

impl MatchKind {
    /// Coarse tier for jumping between match levels in TUI (0 = Exact .. 5 = Scattered).
    pub const fn tier(self) -> u8 {
        match self {
            Self::Exact | Self::ExactStem => 0,
            Self::Prefix => 1,
            Self::Substring => 2,
            Self::Subsequence => 3,
            Self::Typo => 4,
            Self::Scattered => 5,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Exact | Self::ExactStem => "Exact",
            Self::Prefix => "Prefix",
            Self::Substring => "Substring",
            Self::Subsequence => "Fuzzy",
            Self::Typo => "Typo",
            Self::Scattered => "Scattered",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchScore {
    pub score: i32,
    pub kind: MatchKind,
}

/// Fast, zero-allocation, zero-false-negative prefilter for ASCII terms and candidates.
///
/// Non-ASCII inputs bypass the bitmask prefilter.
#[inline]
pub fn passes_prefilter(term: &QueryTerm, candidate: &[u8]) -> bool {
    passes_prefilter_mode(term, candidate, MatchMode::Typo)
}

#[inline]
pub fn passes_prefilter_mode(term: &QueryTerm, candidate: &[u8], mode: MatchMode) -> bool {
    if term.is_glob {
        return true; // as fast to match as to filter
    }
    if term.lower.is_empty() {
        return true;
    }
    if !term.is_ascii {
        return true;
    }

    let max_edits = if mode == MatchMode::Typo {
        term.max_edits as usize
    } else {
        0
    };
    if candidate.len() + max_edits < term.lower.len() {
        return false;
    }

    let mut cand_mask: u64 = 0;
    for &b in candidate {
        if b >= 0x80 {
            // Non-ASCII byte present in candidate: bypass ASCII bitmask prefilter.
            return true;
        }
        let lc = b.to_ascii_lowercase();
        if lc.is_ascii_lowercase() {
            cand_mask |= 1u64 << (lc - b'a');
        } else if lc.is_ascii_digit() {
            cand_mask |= 1u64 << (26 + (lc - b'0'));
        }
    }

    let missing = (term.char_mask & !cand_mask).count_ones() as usize;
    missing <= max_edits
}

/// Match `term` against a single candidate using full (`MatchMode::Typo`) matching.
pub fn match_term(term: &QueryTerm, candidate: &[u8]) -> Option<MatchScore> {
    match_term_with_mode(term, candidate, MatchMode::Typo)
}

/// Match `term` against a single candidate up to the fuzziness allowed by `mode`.
///
/// Order of evaluation:
/// 1. Exact / Exact stem (e.g. `nginx` -> `nginx.conf`)
/// 2. Prefix
/// 3. Substring (best word-boundary occurrence)
/// 4. Tight fuzzy subsequence (with low penalty for skipping separators so `minfil` -> `Min Fil.pdf`)
/// 5. Typo-tolerant Optimal String Alignment (Damerau-Levenshtein) on subwords
///    (split on `.`, `_`, `-`, space, `/` and CamelCase transitions, plus adjacent subword pairs).
/// 6. Scattered subsequence, which is more likely a coincidence than a misspelled word is
pub fn match_term_with_mode(
    term: &QueryTerm,
    candidate: &[u8],
    mode: MatchMode,
) -> Option<MatchScore> {
    if term.lower.is_empty() {
        return Some(MatchScore {
            score: 0,
            kind: MatchKind::Exact,
        });
    }
    if candidate.is_empty() {
        return None;
    }

    if term.is_glob {
        // The order is decided by where the file is, as for a filter: all names match equally well.
        return glob_match(&term.lower, candidate, None)
            .then_some(MatchScore { score: 5_000, kind: MatchKind::Exact });
    }

    if !passes_prefilter_mode(term, candidate, mode) {
        return None;
    }

    let needle = &term.lower;

    // 1. Exact match (case-insensitive)
    if candidate.len() == needle.len() && eq_ignore_ascii_case(candidate, needle) {
        let case_bonus = if term.has_upper && candidate == term.raw.as_bytes() {
            150
        } else {
            0
        };
        return Some(MatchScore {
            score: 10_000 + case_bonus,
            kind: MatchKind::Exact,
        });
    }

    // 1b. Exact stem match (e.g. `nginx` matches `nginx.conf`)
    if let Some(dot) = candidate.iter().rposition(|&b| b == b'.') {
        if dot > 0 && dot == needle.len() && eq_ignore_ascii_case(&candidate[..dot], needle) {
            let case_bonus = if term.has_upper && &candidate[..dot] == term.raw.as_bytes() {
                120
            } else {
                0
            };
            return Some(MatchScore {
                score: 9_200 + case_bonus - ((candidate.len() - dot) as i32 * 4),
                kind: MatchKind::ExactStem,
            });
        }
    }

    if mode == MatchMode::Exact {
        return None;
    }

    // 2. Prefix match
    if candidate.len() > needle.len() && eq_ignore_ascii_case(&candidate[..needle.len()], needle) {
        let next_b = candidate[needle.len()];
        let boundary_bonus = if is_separator(next_b) || is_camel_boundary(candidate, needle.len()) {
            450
        } else {
            0
        };
        let extra_len = (candidate.len() - needle.len()).min(64) as i32;
        let case_bonus = if term.has_upper && &candidate[..needle.len()] == term.raw.as_bytes() {
            100
        } else {
            0
        };
        return Some(MatchScore {
            score: 8_000 + boundary_bonus + case_bonus - extra_len * 8,
            kind: MatchKind::Prefix,
        });
    }

    // 3. Best substring match
    if let Some(sub) = best_substring_match(term, candidate) {
        return Some(sub);
    }

    if mode == MatchMode::Substring {
        return None;
    }

    // 4. Tight fuzzy subsequence match
    let seq = fuzzy_subsequence_match(term, candidate);
    if mode == MatchMode::Fuzzy || seq.is_some_and(|m| m.kind == MatchKind::Subsequence) {
        return seq;
    }

    // 5. Typo tolerance via Optimal String Alignment (Damerau-Levenshtein) on subwords
    if term.max_edits > 0 {
        if let Some(typo) = typo_subword_match(term, candidate) {
            return Some(typo);
        }
    }

    // 6. Scattered subsequence match
    seq
}

/// Returns byte indices in `candidate` that should be highlighted for `terms` (only called on displayed results).
pub fn highlight_positions(candidate: &[u8], terms: &[QueryTerm]) -> Vec<bool> {
    let mut marks = vec![false; candidate.len()];
    for term in terms {
        if term.lower.is_empty() {
            continue;
        }
        if term.is_glob {
            let mut positions = Vec::new();
            if glob_match(&term.lower, candidate, Some(&mut positions)) {
                for p in positions {
                    marks[p] = true;
                }
            }
            continue;
        }
        let needle = &term.lower;
        // Prefer contiguous substring highlight if present
        if let Some(pos) = find_best_substring_pos(candidate, needle) {
            for m in &mut marks[pos..pos + needle.len()] {
                *m = true;
            }
            continue;
        }
        // Otherwise try subsequence positions
        if let Some(positions) = subsequence_positions(candidate, needle) {
            for p in positions {
                marks[p] = true;
            }
            continue;
        }
        // Otherwise highlight the best typo-matched subword span
        if term.max_edits > 0 {
            if let Some((start, end)) = best_typo_span(term, candidate) {
                for m in &mut marks[start..end.min(candidate.len())] {
                    *m = true;
                }
            }
        }
    }
    marks
}

#[inline]
fn eq_ignore_ascii_case(cand: &[u8], lower_needle: &[u8]) -> bool {
    if cand.len() != lower_needle.len() {
        return false;
    }
    cand.iter()
        .zip(lower_needle.iter())
        .all(|(&c, &n)| c.to_ascii_lowercase() == n)
}

/// Whether all of `name` matches `pattern` (in lower case), where `*` stands for any characters and `?` for
/// one. Writes the positions of the other characters to `literal`.
pub fn glob_match(pattern: &[u8], name: &[u8], mut literal: Option<&mut Vec<usize>>) -> bool {
    let (mut p, mut n) = (0, 0);
    // After the last `*`: its position, where the rest of the name starts, and the length of `literal`.
    let mut star: Option<(usize, usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some(b'*') => {
                star = Some((p, n, literal.as_ref().map_or(0, |l| l.len())));
                p += 1;
            }
            Some(b'?') => {
                p += 1;
                n = next_char(name, n);
            }
            Some(&c) if c == name[n].to_ascii_lowercase() => {
                if let Some(l) = &mut literal {
                    l.push(n);
                }
                p += 1;
                n += 1;
            }
            _ => {
                // Let the last `*` take one more character and try again.
                let Some((at, from, len)) = star else {
                    return false;
                };
                let from = next_char(name, from);
                star = Some((at, from, len));
                if let Some(l) = &mut literal {
                    l.truncate(len);
                }
                p = at + 1;
                n = from;
            }
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

/// Start of the character after the one at `at`. Every invalid UTF-8 byte counts as a character.
fn next_char(name: &[u8], at: usize) -> usize {
    let len = match name[at] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    let is_whole = name.get(at + 1..at + len).is_some_and(|rest| rest.iter().all(|b| b & 0xc0 == 0x80));
    if is_whole { at + len } else { at + 1 }
}

#[inline]
pub fn is_separator(b: u8) -> bool {
    matches!(b, b'/' | b' ' | b'_' | b'-' | b'.' | b'\t')
}

#[inline]
fn is_camel_boundary(bytes: &[u8], idx: usize) -> bool {
    idx > 0
        && idx < bytes.len()
        && bytes[idx].is_ascii_uppercase()
        && bytes[idx - 1].is_ascii_lowercase()
}

#[inline]
fn is_word_start(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || is_separator(bytes[idx - 1]) || is_camel_boundary(bytes, idx)
}

fn find_best_substring_pos(candidate: &[u8], lower_needle: &[u8]) -> Option<usize> {
    if lower_needle.is_empty() || candidate.len() < lower_needle.len() {
        return None;
    }
    let first = lower_needle[0];
    let limit = candidate.len() - lower_needle.len();
    let mut best: Option<(usize, i32)> = None;

    for i in 0..=limit {
        if candidate[i].to_ascii_lowercase() == first
            && eq_ignore_ascii_case(&candidate[i..i + lower_needle.len()], lower_needle)
        {
            let mut rank = -(i as i32 * 4);
            if is_word_start(candidate, i) {
                rank += 600;
            }
            let end = i + lower_needle.len();
            if end == candidate.len() || is_separator(candidate[end]) || is_camel_boundary(candidate, end) {
                rank += 300;
            }
            if best.is_none_or(|(_, br)| rank > br) {
                best = Some((i, rank));
            }
        }
    }
    best.map(|(p, _)| p)
}

fn best_substring_match(term: &QueryTerm, candidate: &[u8]) -> Option<MatchScore> {
    let pos = find_best_substring_pos(candidate, &term.lower)?;
    let end = pos + term.lower.len();
    let mut score = 6_500;
    if is_word_start(candidate, pos) {
        score += 700;
    }
    if end == candidate.len() || is_separator(candidate[end]) || is_camel_boundary(candidate, end) {
        score += 300;
    }
    if term.has_upper && &candidate[pos..end] == term.raw.as_bytes() {
        score += 100;
    }
    let extra = (candidate.len() - term.lower.len()).min(64) as i32;
    score -= (pos.min(48) as i32) * 8 + extra * 4;

    Some(MatchScore {
        score,
        kind: MatchKind::Substring,
    })
}

/// Tight fuzzy subsequence match with separator-friendly gap scoring and spread rejection.
fn fuzzy_subsequence_match(term: &QueryTerm, candidate: &[u8]) -> Option<MatchScore> {
    let needle = &term.lower;
    if candidate.len() < needle.len() || needle.len() < 2 {
        return None;
    }

    // Try starting from each occurrence of needle[0] (prioritizing word starts) and keep the best score.
    let first = needle[0];
    let mut best: Option<MatchScore> = None;

    for start in 0..=(candidate.len() - needle.len()) {
        if candidate[start].to_ascii_lowercase() != first {
            continue;
        }
        // To keep search fast on very long filenames, only try alternative start points that are word starts
        // after the first occurrence.
        if best.is_some() && !is_word_start(candidate, start) {
            continue;
        }

        if let Some(found) = score_subsequence_from(term, candidate, start) {
            if best.is_none_or(|b| found.score > b.score) {
                best = Some(found);
            }
        }
    }

    best
}

fn score_subsequence_from(term: &QueryTerm, candidate: &[u8], start: usize) -> Option<MatchScore> {
    let needle = &term.lower;
    let raw = term.raw.as_bytes();
    let mut ci = start;
    let mut prev_match: Option<usize> = None;
    let mut score: i32 = 4_500;
    let mut skipped_non_sep: usize = 0;
    let mut boundary_hits: usize = 0;
    let mut consecutive_run: i32 = 0;
    let starts_mid_word = !is_word_start(candidate, start);
    // Whether a later word was entered in the middle, instead of at its first letter.
    let mut enters_mid_word = false;
    let mut several_words = false;

    for (ni, &nb) in needle.iter().enumerate() {
        // For phrases, a space in the query should match a separator in the candidate.
        let found = if term.is_phrase && nb == b' ' {
            let mut pos = None;
            for j in ci..candidate.len() {
                if is_separator(candidate[j]) {
                    pos = Some(j);
                    break;
                }
            }
            pos
        } else {
            let mut pos = None;
            let mut first_pos = None;
            for j in ci..candidate.len() {
                if candidate[j].to_ascii_lowercase() == nb {
                    if first_pos.is_none() {
                        first_pos = Some(j);
                    }
                    // Prefer an immediate consecutive match or a nearby word boundary match.
                    if prev_match.is_some_and(|p| j == p + 1) || is_word_start(candidate, j) {
                        // Only jump ahead to a word boundary if it doesn't skip too much.
                        if first_pos.is_some_and(|fp| j - fp <= 8) {
                            pos = Some(j);
                            break;
                        }
                    }
                }
            }
            pos.or(first_pos)
        };

        let matched_idx = found?;

        if let Some(prev) = prev_match {
            if matched_idx == prev + 1 {
                consecutive_run += 1;
                score += 110 + (consecutive_run.min(5) * 20);
            } else {
                consecutive_run = 0;
                let new_word = (prev + 1..=matched_idx).any(|i| is_word_start(candidate, i));
                several_words |= new_word;
                enters_mid_word |= new_word && !is_word_start(candidate, matched_idx);
                for &skipped in &candidate[prev + 1..matched_idx] {
                    if is_separator(skipped) {
                        // Very small penalty for skipping separators so `minfil` -> `Min Fil.pdf` ranks high!
                        score -= 4;
                    } else {
                        skipped_non_sep += 1;
                        score -= 28;
                    }
                }
            }
        } else if matched_idx == 0 {
            score += 220;
        } else {
            score -= (matched_idx.min(32) as i32) * 8;
        }

        if is_word_start(candidate, matched_idx) {
            boundary_hits += 1;
            score += 150;
        }
        if term.has_upper && candidate[matched_idx] == raw[ni] {
            score += 25;
        }

        prev_match = Some(matched_idx);
        ci = matched_idx + 1;
    }

    // Reject overly spread-out subsequence matches.
    let is_acronym = boundary_hits == needle.len();
    let max_allowed_skips = if term.is_phrase {
        needle.len()
    } else if needle.len() <= 3 {
        // Short 2-3 char queries must either be pure initials (e.g. `mcf` -> `MyConfigFile`)
        // or skip only separators (zero non-separator skips), preventing `etc` -> `extra.conf`.
        if is_acronym { 24 } else { 0 }
    } else {
        (needle.len() * 2).max(6)
    };

    if skipped_non_sep > max_allowed_skips {
        return None;
    }

    let extra_tail = candidate.len().saturating_sub(ci).min(48) as i32;
    score -= extra_tail * 3;

    // Abbreviations (`mgmt` -> `management`) and a left-out letter in one word (`confg` -> `myconfig`) are
    // likely meant, but not letters from the end of one word and the start of the next.
    let max_skipped_mid_word = if several_words { 0 } else { 1 };
    if enters_mid_word && skipped_non_sep > 0 || starts_mid_word && skipped_non_sep > max_skipped_mid_word {
        // 300 to 900, which is less than any misspelled word gets.
        let score = 300 + (score.clamp(2_400, 4_800) - 2_400) / 4;
        return Some(MatchScore { score, kind: MatchKind::Scattered });
    }
    // With several letters left out, the lead over misspelled words (at most 3400) must be less than what noisy
    // directories cost. Otherwise copies hide the user's own files.
    if skipped_non_sep > 1 && !is_acronym {
        score -= 1_200;
    }
    Some(MatchScore { score: score.max(2_700), kind: MatchKind::Subsequence })
}

fn subsequence_positions(candidate: &[u8], lower_needle: &[u8]) -> Option<Vec<usize>> {
    let mut positions = Vec::with_capacity(lower_needle.len());
    let mut ci = 0;
    for &nb in lower_needle {
        let mut found = None;
        for j in ci..candidate.len() {
            if candidate[j].to_ascii_lowercase() == nb {
                found = Some(j);
                break;
            }
        }
        let idx = found?;
        positions.push(idx);
        ci = idx + 1;
    }
    Some(positions)
}

/// Extract subword byte ranges `(start, end)` split on separators and CamelCase boundaries.
/// Writes into stack array to avoid heap allocations in the hot search loop.
fn split_subwords(candidate: &[u8], out: &mut [(usize, usize); 32]) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i < candidate.len() && count < out.len() {
        while i < candidate.len() && is_separator(candidate[i]) {
            i += 1;
        }
        if i >= candidate.len() {
            break;
        }
        let start = i;
        i += 1;
        while i < candidate.len() && !is_separator(candidate[i]) {
            if is_camel_boundary(candidate, i) {
                break;
            }
            i += 1;
        }
        out[count] = (start, i);
        count += 1;
    }
    count
}

/// Whether the only difference is that two letters next to each other have changed places, which is one of the
/// most common typing errors and seldom a coincidence.
fn is_swapped(lower_needle: &[u8], word: &[u8]) -> bool {
    let Some(i) = lower_needle.iter().zip(word).position(|(&a, b)| a != b.to_ascii_lowercase()) else {
        return false;
    };
    lower_needle.len() == word.len()
        && i + 1 < word.len()
        && lower_needle[i] == word[i + 1].to_ascii_lowercase()
        && lower_needle[i + 1] == word[i].to_ascii_lowercase()
        && eq_ignore_ascii_case(&word[i + 2..], &lower_needle[i + 2..])
}

fn typo_subword_match(term: &QueryTerm, candidate: &[u8]) -> Option<MatchScore> {
    let needle = &term.lower;
    let max_edits = term.max_edits as usize;
    if max_edits == 0 || needle.len() > 60 {
        return None;
    }

    let mut subwords = [(0usize, 0usize); 32];
    let sw_count = split_subwords(candidate, &mut subwords);
    if sw_count == 0 {
        return None;
    }

    let mut best: Option<(usize, i32)> = None; // (edits, score)

    // 1. Check individual subwords (e.g. `ngnix` vs `nginx` in `nginx.conf`)
    for idx in 0..sw_count {
        let (s, e) = subwords[idx];
        let word = &candidate[s..e];
        if let Some(d) = osa_distance_word(needle, word, max_edits) {
            let mut score = 3_200 - (d as i32 * 900);
            if idx == 0 {
                score += 180;
            } else {
                score -= (idx.min(8) as i32) * 35;
            }
            if !word.is_empty() && word[0].to_ascii_lowercase() == needle[0] {
                score += 120;
            }
            let len_diff = word.len().abs_diff(needle.len()) as i32;
            score -= len_diff * 25;
            if is_swapped(needle, word) {
                score += 800;
            }
            if best.is_none_or(|(_, bs)| score > bs) {
                best = Some((d, score));
            }
        } else if word.len() > needle.len() + max_edits && needle.len() >= 5 {
            // Prefix typo match for longer subwords (e.g. `documnt` vs `documentation`)
            let pref_len = (needle.len() + 1).min(word.len());
            if let Some(d) = osa_distance_word(needle, &word[..pref_len], max_edits) {
                let mut score = 2_800 - (d as i32 * 900);
                if idx == 0 {
                    score += 140;
                }
                if word[0].to_ascii_lowercase() == needle[0] {
                    score += 100;
                }
                if best.is_none_or(|(_, bs)| score > bs) {
                    best = Some((d, score));
                }
            }
        }
    }

    // 2. Check adjacent subword pairs (handles CamelCase compounds like `MyConfg` -> `MyConfig`
    //    or omitted spaces like `minfl` -> `Min Fil` or `ngnixconf` -> `nginx.conf`).
    if sw_count >= 2 && best.is_none_or(|(d, _)| d > 1) {
        let mut pair_buf = [0u8; 64];
        for idx in 0..(sw_count - 1) {
            let (s1, e1) = subwords[idx];
            let (s2, e2) = subwords[idx + 1];
            let len1 = e1 - s1;
            let len2 = e2 - s2;
            if len1 + len2 <= pair_buf.len() {
                pair_buf[..len1].copy_from_slice(&candidate[s1..e1]);
                pair_buf[len1..len1 + len2].copy_from_slice(&candidate[s2..e2]);
                let combined = &pair_buf[..len1 + len2];
                if let Some(d) = osa_distance_word(needle, combined, max_edits) {
                    let mut score = 3_000 - (d as i32 * 900);
                    if idx == 0 {
                        score += 140;
                    }
                    if best.is_none_or(|(_, bs)| score > bs) {
                        best = Some((d, score));
                    }
                }
            }
        }
    }

    // 3. For quoted phrases (e.g. `"min fl"` -> `"Min Fil.pdf"`), also compare directly against
    //    spanning subword slice including original separators.
    if term.is_phrase && best.is_none() {
        let (s0, _) = subwords[0];
        let end = (s0 + needle.len() + max_edits).min(candidate.len());
        if let Some(d) = osa_distance_word(needle, &candidate[s0..end], max_edits) {
            let score = 3_000 - (d as i32 * 900);
            best = Some((d, score));
        }
    }

    best.map(|(_, score)| MatchScore {
        score,
        kind: MatchKind::Typo,
    })
}

fn best_typo_span(term: &QueryTerm, candidate: &[u8]) -> Option<(usize, usize)> {
    let needle = &term.lower;
    let max_edits = term.max_edits as usize;
    let mut subwords = [(0usize, 0usize); 32];
    let sw_count = split_subwords(candidate, &mut subwords);
    let mut best: Option<(usize, (usize, usize))> = None;

    for idx in 0..sw_count {
        let (s, e) = subwords[idx];
        if let Some(d) = osa_distance_word(needle, &candidate[s..e], max_edits) {
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, (s, e)));
            }
        }
    }
    if best.is_none() && sw_count >= 2 {
        let mut pair_buf = [0u8; 64];
        for idx in 0..(sw_count - 1) {
            let (s1, e1) = subwords[idx];
            let (s2, e2) = subwords[idx + 1];
            let len1 = e1 - s1;
            let len2 = e2 - s2;
            if len1 + len2 <= pair_buf.len() {
                pair_buf[..len1].copy_from_slice(&candidate[s1..e1]);
                pair_buf[len1..len1 + len2].copy_from_slice(&candidate[s2..e2]);
                if let Some(d) = osa_distance_word(needle, &pair_buf[..len1 + len2], max_edits) {
                    if best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, (s1, e2)));
                    }
                }
            }
        }
    }
    best.map(|(_, span)| span)
}

/// Optimal String Alignment (restricted Damerau-Levenshtein) distance with early threshold cutoff.
/// Stack-allocated (zero heap allocations) for words up to 63 bytes.
/// `a` is already ASCII-lowercased; `b` is lowercased on the fly.
pub fn osa_distance_word(a: &[u8], b: &[u8], max_dist: usize) -> Option<usize> {
    let n = a.len();
    let m = b.len();
    if n.abs_diff(m) > max_dist {
        return None;
    }
    if n == 0 {
        return (m <= max_dist).then_some(m);
    }
    if m == 0 {
        return (n <= max_dist).then_some(n);
    }
    if n >= 64 || m >= 64 {
        return None;
    }

    let inf = (max_dist + 1) as u8;
    let mut prev2 = [inf; 64];
    let mut prev1 = [inf; 64];
    let mut curr = [inf; 64];

    for j in 0..=m {
        prev1[j] = j.min(max_dist + 1) as u8;
    }

    for i in 1..=n {
        curr[0] = i.min(max_dist + 1) as u8;
        let ai = a[i - 1];
        let mut row_min = curr[0];

        let j_start = i.saturating_sub(max_dist).max(1);
        let j_end = (i + max_dist).min(m);

        if j_start > 1 {
            curr[j_start - 1] = inf;
        }

        for j in j_start..=j_end {
            let bj = b[j - 1].to_ascii_lowercase();
            let cost = if ai == bj { 0 } else { 1 };

            let del = prev1[j].saturating_add(1);
            let ins = curr[j - 1].saturating_add(1);
            let sub = prev1[j - 1].saturating_add(cost);
            let mut val = del.min(ins).min(sub);

            // Adjacent transposition (e.g. `ni` <-> `in` in `ngnix` vs `nginx`)
            if i > 1
                && j > 1
                && ai == b[j - 2].to_ascii_lowercase()
                && a[i - 2] == bj
            {
                val = val.min(prev2[j - 2].saturating_add(1));
            }

            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if j_end < m {
            curr[j_end + 1] = inf;
        }

        if row_min as usize > max_dist {
            return None;
        }

        prev2[..=m].copy_from_slice(&prev1[..=m]);
        prev1[..=m].copy_from_slice(&curr[..=m]);
    }

    let dist = prev1[m] as usize;
    (dist <= max_dist).then_some(dist)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(s: &str) -> QueryTerm {
        QueryTerm::new(s.to_string(), s.contains(' '))
    }

    /// The examples in the manual page and the README.
    #[test]
    fn documented_match_mode_examples_hold() {
        use MatchMode::*;
        // (query, name, strictest mode that finds it)
        for (query, name, mode) in [
            ("nginx", "nginx", Some(Exact)),
            ("nginx", "nginx.conf", Some(Exact)),
            ("nginx", "my_nginx.txt", Some(Substring)),
            ("minfil", "Min Fil.pdf", Some(Fuzzy)),
            ("mcf", "MyConfigFile.rs", Some(Fuzzy)),
            ("ngnix", "nginx.conf", Some(Typo)),
            ("documnt", "Document 2026.pdf", Some(Fuzzy)), // a left-out letter is a gap
            ("dokument", "Document 2026.pdf", Some(Typo)),
            // Wrong, extra and swapped letters; one error in 4-6 letters, two in longer words.
            ("nginz", "nginx", Some(Typo)),
            ("nginxx", "nginx", Some(Typo)),
            ("ngniz", "nginx", None),
            ("dokumnt", "document", Some(Typo)),
            ("ect", "etc", None),
        ] {
            let term = QueryTerm::new(query.to_string(), false);
            let found = MatchMode::ALL
                .iter()
                .copied()
                .find(|&m| match_term_with_mode(&term, name.as_bytes(), m).is_some());
            assert_eq!(found, mode, "{query} -> {name}");
        }
    }

    #[test]
    fn typo_transposition_on_subword() {
        let t = term("ngnix");
        let m = match_term(&t, b"nginx.conf").expect("ngnix should match nginx.conf");
        assert_eq!(m.kind, MatchKind::Typo);
    }

    #[test]
    fn typo_missing_extra_and_substituted_char_on_subword() {
        // Missing char (`confg` -> `config.toml`) is caught by tight subsequence or typo
        let t_missing = term("confg");
        assert!(match_term(&t_missing, b"config.toml").is_some());

        // Substitution (`confxg` -> `config.toml`) must be caught by typo matcher
        let t_sub = term("confxg");
        let m_sub = match_term(&t_sub, b"config.toml").expect("confxg should match config.toml");
        assert_eq!(m_sub.kind, MatchKind::Typo);

        // Extra char (`conffig` -> `config.toml`) must be caught by typo matcher
        let t_extra = term("conffig");
        let m_extra = match_term(&t_extra, b"config.toml").expect("conffig should match config.toml");
        assert_eq!(m_extra.kind, MatchKind::Typo);
    }

    #[test]
    fn scattered_letters_rank_below_misspelled_words() {
        use MatchKind::*;
        for (query, name, kind) in [
            ("ngnix", "config-unix.h.cmake", Scattered),
            ("ngnix", "SyncEngineWidget-x", Scattered),
            ("ngnix", "nonblocking_unix.go", Scattered), // one letter, but in the middle of another word
            ("raedme", "_generated_metadata.json", Scattered), // from one word into the next
            ("ngnix", "nginx.conf", Typo),
            ("minfil", "Min Fil.pdf", Subsequence),
            ("mcf", "MyConfigFile.rs", Subsequence),
            ("mgmt", "management.py", Subsequence),
            ("documnt", "Document 2026.pdf", Subsequence),
            ("confg", "myconfig.toml", Subsequence), // only one letter is left out
            ("infil", "Min Fil.pdf", Subsequence),   // only the space is left out
        ] {
            assert_eq!(match_term(&term(query), name.as_bytes()).map(|m| m.kind), Some(kind), "{query} {name}");
        }
        // Even the best scattered match has a lower score than the worst misspelled one.
        let scattered = match_term(&term("ngnix"), b"angnaaix").unwrap();
        let typo = match_term(&term("dokumnet"), b"a-b-c-d-e-f-g-h-i-document").unwrap();
        assert_eq!((scattered.kind, typo.kind), (Scattered, Typo));
        assert!(0 < scattered.score && scattered.score < typo.score);
        // Left-out letters still beat a misspelled word, but not by more than noisy directories cost.
        let left_out = match_term(&term("ngnix"), b"nginx.nix").unwrap();
        let typo = match_term(&term("ngnix"), b"nginx.conf").unwrap();
        assert!((1..2_000).contains(&(left_out.score - typo.score)));
        // Fuzzy finds them as well, since it only leaves out misspelled words.
        assert!(match_term_with_mode(&term("ngnix"), b"config-unix.h", MatchMode::Fuzzy).is_some());
    }

    #[test]
    fn swapped_letters_rank_above_other_misspellings() {
        for (query, word, swapped) in [
            ("raedme", "README", true),
            ("ngnix", "nginx", true),
            ("ngnxi", "nginx", false), // two swaps
            ("readme", "readme", false),
            ("readmx", "readme", false),
            ("raedm", "readme", false),
            ("ab", "ba", true),
        ] {
            assert_eq!(is_swapped(query.as_bytes(), word.as_bytes()), swapped, "{query} {word}");
        }
        let score = |query: &str, name: &str| match_term(&term(query), name.as_bytes()).unwrap().score;
        assert!(score("raedme", "README.md") > score("reabme", "README.md") + 700);
        assert!(score("readme", "my-readme.txt") > score("raedme", "README.md"));
    }

    #[test]
    fn space_in_filename_matched_by_joined_query() {
        let t = term("minfil");
        let m = match_term(&t, b"Min Fil.pdf").expect("minfil should match Min Fil.pdf");
        assert_eq!(m.kind, MatchKind::Subsequence);
        assert!(m.score > 4500);
    }

    #[test]
    fn mixed_case_and_camelcase_boundaries() {
        let t = term("mcf");
        let m = match_term(&t, b"MyConfigFile.rs").expect("mcf acronym should match MyConfigFile.rs");
        assert_eq!(m.kind, MatchKind::Subsequence);

        let t2 = term("myconfig");
        let m2 = match_term(&t2, b"MyConfigFile.rs").unwrap();
        assert_eq!(m2.kind, MatchKind::Prefix);
    }

    #[test]
    fn short_query_has_zero_typo_budget_and_rejects_spread_out_noise() {
        let t = term("abc");
        assert_eq!(t.max_edits, 0);
        // Too spread out across non-word-boundaries
        assert!(match_term(&t, b"axxxxxxxxbyyyyyyyyc.txt").is_none());
        // No typos for 3-char queries
        assert!(match_term(&t, b"abd.txt").is_none());
    }

    #[test]
    fn prefilter_never_rejects_valid_typo_or_non_ascii() {
        let t = term("ngnix");
        assert!(passes_prefilter(&t, b"nginx.conf"));
        let t2 = term("faktura");
        assert!(passes_prefilter(&t2, "Faktura_år_2026.pdf".as_bytes()));
    }

    #[test]
    fn ordering_exact_gt_prefix_gt_substring_gt_subseq_gt_typo() {
        let t = term("nginx");
        let exact = match_term(&t, b"nginx").unwrap();
        let stem = match_term(&t, b"nginx.conf").unwrap();
        let pref = match_term(&t, b"nginx_proxy.conf").unwrap();
        let sub = match_term(&t, b"my_nginx.conf").unwrap();

        let t_typo = term("ngnix");
        let typo = match_term(&t_typo, b"nginx.conf").unwrap();

        assert!(exact.score > stem.score);
        assert!(stem.score > pref.score);
        assert!(pref.score > sub.score);
        assert!(sub.score > typo.score);
    }

    #[test]
    fn match_mode_filters_levels_from_exact_down_to_typo() {
        let t_exact = term("ptop");
        assert!(match_term_with_mode(&t_exact, b"ptop", MatchMode::Exact).is_some());
        assert!(match_term_with_mode(&t_exact, b"ptop.conf", MatchMode::Exact).is_some());
        assert!(match_term_with_mode(&t_exact, b"my_ptop_bin", MatchMode::Exact).is_none());

        assert!(match_term_with_mode(&t_exact, b"my_ptop_bin", MatchMode::Substring).is_some());
        let t_subseq = term("minfil");
        assert!(match_term_with_mode(&t_subseq, b"Min Fil.pdf", MatchMode::Substring).is_none());
        assert!(match_term_with_mode(&t_subseq, b"Min Fil.pdf", MatchMode::Fuzzy).is_some());

        let t_typo = term("ngnix");
        assert!(match_term_with_mode(&t_typo, b"nginx.conf", MatchMode::Fuzzy).is_none());
        assert!(match_term_with_mode(&t_typo, b"nginx.conf", MatchMode::Typo).is_some());
    }

    #[test]
    fn wildcards_match_whole_names() {
        let matches = |pattern: &str, name: &str| {
            let term = QueryTerm::new(pattern.to_string(), false);
            assert!(term.is_glob);
            MatchMode::ALL.iter().all(|&m| match_term_with_mode(&term, name.as_bytes(), m).is_some())
        };
        for (pattern, name) in [
            ("*.conf", "nginx.conf"),
            ("*.CONF", "Nginx.Conf"),
            ("*", ".hidden"),
            ("nginx*", "nginx"),
            ("*a*b", "aabab"),
            ("??.txt", "åä.txt"),
            ("*ö?", "köö"),
            ("a*b*c", "a-b-b-c"),
            ("min?fil*", "min fil.pdf"),
        ] {
            assert!(matches(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in
            [("*.conf", "a.conf.bak"), ("conf*", "a.conf"), ("?.txt", ".txt"), ("??", "å"), ("a*b", "ab.c")]
        {
            assert!(!matches(pattern, name), "{pattern} {name}");
        }
        // Not valid UTF-8, and cut off in the middle of a character.
        assert!(glob_match(b"a??b", b"a\xff\xfeb", None) && glob_match(b"a?", b"a\xe2", None));
        assert!(!QueryTerm::new("*.conf".into(), true).is_glob);

        let marks = highlight_positions(b"a.conf.conf", &[QueryTerm::new("*.conf".into(), false)]);
        assert_eq!(marks.iter().position(|&m| m), Some(6));
    }
}
