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
        assert_eq!(
            match_term(&term(query), name.as_bytes()).map(|m| m.kind),
            Some(kind),
            "{query} {name}"
        );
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
        assert_eq!(
            is_swapped(query.as_bytes(), word.as_bytes()),
            swapped,
            "{query} {word}"
        );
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
        MatchMode::ALL
            .iter()
            .all(|&m| match_term_with_mode(&term, name.as_bytes(), m).is_some())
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
    for (pattern, name) in [
        ("*.conf", "a.conf.bak"),
        ("conf*", "a.conf"),
        ("?.txt", ".txt"),
        ("??", "å"),
        ("a*b", "ab.c"),
    ] {
        assert!(!matches(pattern, name), "{pattern} {name}");
    }
    // Not valid UTF-8, and cut off in the middle of a character.
    assert!(glob_match(b"a??b", b"a\xff\xfeb", None) && glob_match(b"a?", b"a\xe2", None));
    assert!(!QueryTerm::new("*.conf".into(), true).is_glob);

    let marks = highlight_positions(b"a.conf.conf", &[QueryTerm::new("*.conf".into(), false)]);
    assert_eq!(marks.iter().position(|&m| m), Some(6));
}
