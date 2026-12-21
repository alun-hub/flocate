use crate::classify::TypeFlags;
use crate::search::filter::{Detail, FileFilter, SortOrder};
use crate::search::matcher::MatchMode;

/// Whether `pattern` has wildcards.
pub fn is_glob(pattern: &[u8]) -> bool {
    pattern.iter().any(|b| matches!(b, b'*' | b'?'))
}

/// A single compiled positive search term.
#[derive(Clone, Debug)]
pub struct QueryTerm {
    pub raw: String,
    pub lower: Vec<u8>,
    pub has_upper: bool,
    pub is_phrase: bool,
    /// Contains `*` or `?`, and must match the whole name. Never set for phrases.
    pub is_glob: bool,
    pub is_ascii: bool,
    pub char_mask: u64,
    pub max_edits: u8,
}

impl QueryTerm {
    pub fn new(raw: String, is_phrase: bool) -> Self {
        let bytes = raw.as_bytes();
        let is_ascii = bytes.is_ascii();
        let has_upper = bytes.iter().any(|b| b.is_ascii_uppercase());
        let lower: Vec<u8> = bytes.iter().map(|b| b.to_ascii_lowercase()).collect();
        let char_mask = compute_alnum_mask(&lower);

        let effective_len = if is_phrase {
            lower.iter().filter(|b| !b.is_ascii_whitespace()).count()
        } else {
            lower.len()
        };

        let max_edits = match effective_len {
            0..=3 => 0,
            4..=6 => 1,
            _ => 2,
        };

        let is_glob = !is_phrase && is_glob(&lower);
        Self {
            raw,
            lower,
            has_upper,
            is_phrase,
            is_glob,
            is_ascii,
            char_mask,
            max_edits,
        }
    }
}

/// Parsed search query combining positive terms, type filters, exclusions, dir filter, match mode, and optional content grep.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub terms: Vec<QueryTerm>,
    pub type_filter: TypeFlags,
    pub excludes: Vec<Vec<u8>>,
    pub dir_filter: Option<Vec<u8>>,
    pub match_mode: MatchMode,
    pub content_query: Option<String>,
    /// `changed:` and `size:`.
    pub filter: FileFilter,
    pub sort: SortOrder,
    /// Why a filter in the query was ignored.
    pub problem: Option<String>,
}

impl Query {
    /// Parse from CLI positional arguments + explicit flags (`-t`, `--exclude`, `-d`).
    pub fn from_cli(
        raw_args: &[String],
        cli_types: &[String],
        cli_excludes: &[String],
        cli_dir: Option<&str>,
    ) -> Result<Self, String> {
        let mut query = Query::default();

        for t_spec in cli_types {
            for part in t_spec.split(',') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                let tf = TypeFlags::from_name(p).ok_or_else(|| {
                    format!(
                        "Unknown file type '{p}'. Available types: {}",
                        TypeFlags::all_type_names().join(", ")
                    )
                })?;
                query.type_filter = query.type_filter.union(tf);
            }
        }

        for ex in cli_excludes {
            if !ex.is_empty() {
                query.excludes.push(
                    ex.as_bytes()
                        .iter()
                        .map(|b| b.to_ascii_lowercase())
                        .collect(),
                );
            }
        }

        if let Some(d) = cli_dir {
            let mut b = d.as_bytes().to_vec();
            while b.len() > 1 && b.last() == Some(&b'/') {
                b.pop();
            }
            if !b.is_empty() {
                query.dir_filter = Some(b);
            }
        }

        for arg in raw_args {
            if arg.is_empty() {
                continue;
            }
            // A CLI argument containing whitespace came from shell quoting (e.g. `flocate "min fil"`).
            if arg.bytes().any(|b| b.is_ascii_whitespace()) {
                query.terms.push(QueryTerm::new(arg.clone(), true));
                continue;
            }
            // Quotes that the shell left in place, as in `flocate '"size:big"'`: search for exactly this.
            if let Some(word) = arg.strip_prefix('"').and_then(|w| w.strip_suffix('"')) {
                if !word.is_empty() {
                    query.terms.push(QueryTerm::new(word.to_string(), true));
                }
                continue;
            }
            if let Some(added) = query.filter.add_token(arg) {
                added?;
                continue;
            }
            if let Some(rest) = arg.strip_prefix('@') {
                if let Some(tf) = TypeFlags::from_name(rest) {
                    query.type_filter = query.type_filter.union(tf);
                    continue;
                }
            }
            if let Some(rest) = arg.strip_prefix('!') {
                if !rest.is_empty() {
                    query.excludes.push(
                        rest.as_bytes()
                            .iter()
                            .map(|b| b.to_ascii_lowercase())
                            .collect(),
                    );
                    continue;
                }
            }
            query.terms.push(QueryTerm::new(arg.clone(), false));
        }

        Ok(query)
    }

    /// Parse a single query string (for TUI search bar & unit tests), supporting `"quoted phrases"`.
    pub fn parse_str(input: &str) -> Self {
        let mut query = Query::default();
        let bytes = input.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'/' {
                // Inline content search: everything after `/` searches inside matched files
                // (e.g. `nginx @conf /worker_processes` or `/TODO fix`).
                let rest = input[i + 1..].trim();
                if !rest.is_empty() {
                    query.content_query = Some(rest.to_string());
                }
                break;
            }
            if bytes[i] == b'"' {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1;
                }
                let phrase = &input[start..i];
                if i < bytes.len() && bytes[i] == b'"' {
                    i += 1;
                }
                if !phrase.is_empty() {
                    query.terms.push(QueryTerm::new(phrase.to_string(), true));
                }
            } else {
                let start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let tok = &input[start..i];
                if let Some(added) = query.filter.add_token(tok) {
                    query.problem = added.err().or(query.problem);
                    continue;
                }
                if let Some(rest) = tok.strip_prefix('@') {
                    if let Some(tf) = TypeFlags::from_name(rest) {
                        query.type_filter = query.type_filter.union(tf);
                        continue;
                    }
                }
                if let Some(rest) = tok.strip_prefix('!') {
                    if !rest.is_empty() {
                        query.excludes.push(
                            rest.as_bytes()
                                .iter()
                                .map(|b| b.to_ascii_lowercase())
                                .collect(),
                        );
                        continue;
                    }
                }
                query.terms.push(QueryTerm::new(tok.to_string(), false));
            }
        }

        query
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
            && self.type_filter.is_empty()
            && self.excludes.is_empty()
            && self.dir_filter.is_none()
            && self.content_query.is_none()
            && self.filter.is_empty()
    }

    /// What to show next to each result.
    pub fn detail(&self) -> Option<Detail> {
        match self.sort {
            SortOrder::Changed => Some(Detail::Changed),
            SortOrder::Size => Some(Detail::Size),
            SortOrder::Best if self.filter.changed.is_some() => Some(Detail::Changed),
            SortOrder::Best if self.filter.size.is_some() => Some(Detail::Size),
            SortOrder::Best => None,
        }
    }
}

/// Computes a 36-bit mask for ASCII alphanumeric characters (`a-z` in bits 0..26, `0-9` in bits 26..36).
#[inline]
pub fn compute_alnum_mask(bytes: &[u8]) -> u64 {
    let mut mask: u64 = 0;
    for &b in bytes {
        let lc = b.to_ascii_lowercase();
        if lc.is_ascii_lowercase() {
            mask |= 1u64 << (lc - b'a');
        } else if lc.is_ascii_digit() {
            mask |= 1u64 << (26 + (lc - b'0'));
        }
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_phrase_inline_type_and_exclude() {
        let args = vec![
            "etc".to_string(),
            "ngnix".to_string(),
            "min fil".to_string(),
            "@conf".to_string(),
            "!bak".to_string(),
        ];
        let q = Query::from_cli(
            &args,
            &["lib".to_string()],
            &["old".to_string()],
            Some("/etc/"),
        )
        .unwrap();

        assert_eq!(q.terms.len(), 3);
        assert!(!q.terms[0].is_phrase);
        assert_eq!(q.terms[0].max_edits, 0);
        assert_eq!(q.terms[1].max_edits, 1);
        assert!(q.terms[2].is_phrase);
        assert!(q.type_filter.contains(TypeFlags::CONF));
        assert!(q.type_filter.contains(TypeFlags::LIB));
        assert_eq!(q.excludes, vec![b"old".to_vec(), b"bak".to_vec()]);
        assert_eq!(q.dir_filter.as_deref(), Some(&b"/etc"[..]));
    }

    #[test]
    fn parses_quoted_string_query() {
        let q = Query::parse_str(r#"ngnix "min fil" @doc !draft"#);
        assert_eq!(q.terms.len(), 2);
        assert_eq!(q.terms[0].raw, "ngnix");
        assert_eq!(q.terms[1].raw, "min fil");
        assert!(q.terms[1].is_phrase);
        assert!(q.type_filter.contains(TypeFlags::DOC));
        assert_eq!(q.excludes, vec![b"draft".to_vec()]);
    }

    #[test]
    fn quoted_words_are_not_filters() {
        let cli = |arg: &str| Query::from_cli(&[arg.to_string()], &[], &[], None);
        assert!(cli("size:big").is_err());
        assert!(Query::parse_str("size:big").problem.is_some());
        for query in [
            cli("\"size:big\"").unwrap(),
            Query::parse_str("\"size:big\""),
        ] {
            assert!(query.filter.is_empty() && query.problem.is_none());
            assert_eq!(query.terms.len(), 1);
        }
        assert!(!cli("size:1M").unwrap().is_empty());
    }
}
