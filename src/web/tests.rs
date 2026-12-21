use super::api::*;
use super::*;
use crate::index::walker::update_index;
use crate::search::matcher::highlight_positions;
use crate::search::query::Query;
use crate::search::set::{SOURCE_OWN, SOURCE_SHARED};

#[test]
fn decodes_url_query_params() {
    let m = parse_query_params("q=etc+ngnix+%2Flisten%2080&mode=exact&type=conf");
    assert_eq!(m.get("q").map(String::as_str), Some("etc ngnix /listen 80"));
    assert_eq!(m.get("mode").map(String::as_str), Some("exact"));
    assert_eq!(m.get("type").map(String::as_str), Some("conf"));
}

#[test]
fn escapes_json_strings_safely() {
    assert_eq!(json_str("a\"b\\c\nd\x01"), "\"a\\\"b\\\\c\\nd\\u0001\"");
}

#[test]
fn host_guard_allows_loopback_and_rejects_external_or_missing() {
    let cfg = RuntimeConfig::resolve(None, vec![], Some(2));
    let st = WebState::new(
        cfg,
        WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 7878,
            open_browser: false,
            no_check: false,
            is_system: false,
        },
        None,
        None,
        "test-secret-token".into(),
    );
    assert!(st.is_host_allowed(Some("127.0.0.1:7878")));
    assert!(st.is_host_allowed(Some("localhost:7878")));
    assert!(st.is_host_allowed(Some("[::1]:7878")));
    assert!(!st.is_host_allowed(Some("evil.example.com:7878")));
    assert!(!st.is_host_allowed(None));
}

#[test]
fn session_auth_validates_cookie_and_header() {
    let cfg = RuntimeConfig::resolve(None, vec![], Some(2));
    let st = WebState::new(
        cfg,
        WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 7878,
            open_browser: false,
            no_check: false,
            is_system: false,
        },
        None,
        None,
        "s3cr3t-token".into(),
    );

    let mk_req = |headers: HashMap<String, String>| HttpRequest {
        method: "GET".into(),
        path: "/api/stats".into(),
        query: String::new(),
        headers,
        body: String::new(),
    };

    assert!(!st.is_authenticated(&mk_req(HashMap::new())));

    let mut h_cookie = HashMap::new();
    h_cookie.insert(
        "cookie".into(),
        "foo=bar; flocate_session=s3cr3t-token".into(),
    );
    assert!(st.is_authenticated(&mk_req(h_cookie)));

    let mut h_bad = HashMap::new();
    h_bad.insert("cookie".into(), "flocate_session=wrong".into());
    assert!(!st.is_authenticated(&mk_req(h_bad)));

    let mut h_hdr = HashMap::new();
    h_hdr.insert("x-flocate-token".into(), "s3cr3t-token".into());
    assert!(st.is_authenticated(&mk_req(h_hdr)));
}

#[test]
fn usage_follows_folders_with_any_name() {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;
    let base = std::env::temp_dir().join(format!("flocate-web-du-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let odd = base.join(std::ffi::OsString::from_vec(b"root/a&b \xff%41".to_vec()));
    fs::create_dir_all(&odd).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(odd.join("big"), vec![1; 3000]).unwrap();
    fs::write(base.join("root/small"), vec![1; 1000]).unwrap();
    let cfg = RuntimeConfig::resolve(
        Some(base.join("index.floc")),
        vec![base.join("root")],
        Some(2),
    );
    update_index(&cfg, true).unwrap();
    let opts = WebServerOptions {
        bind: "127.0.0.1".into(),
        port: 7878,
        open_browser: false,
        no_check: false,
        is_system: false,
    };
    let st = WebState::new(cfg, opts, None, None, "test-token".into());
    let field = |body: &str, key: &str| -> String {
        let rest = body.split_once(&format!("\"{key}\":")).unwrap().1;
        rest.trim_start_matches('"')
            .split(['"', ','])
            .next()
            .unwrap()
            .to_string()
    };

    let (status, start) = handle_api_usage(&st, "by=size");
    assert_eq!(status, "200 OK");
    assert!(
        start.contains("\"share\":0.7500") && start.contains("\"amount\":\"1000 B\""),
        "{start}"
    );
    let first_row = start.split_once("\"rows\":").unwrap().1;
    let address = field(first_row, "address");
    assert!(address.ends_with("/root/a%26b%20%FF%2541"), "{address}");

    let (_, sub) = handle_api_usage(&st, &format!("by=size&path={address}"));
    assert!(sub.contains("\"name\":\"big\""), "{sub}");
    assert_eq!(field(&sub, "up"), field(&start, "address"));
    // A result of a search leads to the folder it is in.
    let id = field(sub.split_once("\"rows\":").unwrap().1, "id");
    assert_eq!(
        handle_api_usage(&st, &format!("by=size&index=1&id={id}")).1,
        sub
    );

    let (_, files) = handle_api_usage(&st, "files=1");
    assert!(
        files.contains("/big\"") && files.contains("\"name\":\"small\""),
        "{files}"
    );
    let (_, top) = handle_api_usage(&st, "path=top");
    assert!(
        top.contains("\"is_top\":true") && top.contains("\"up\":null"),
        "{top}"
    );
    // Roots have no number, so their folders are opened by path. Others are refused before anything starts.
    assert!(top.contains("\"id\":null"), "{top}");
    if !st.cfg.is_root {
        for path in ["/nowhere", "/", &format!("{address}/big")] {
            let (code, _) = handle_api_open(&st, &format!("index=1&folder=1&path={path}"));
            assert_eq!(code, "404 Not Found", "{path}");
        }
        let (code, _) = handle_api_open(&st, &format!("index=1&path={address}"));
        assert_eq!(code, "400 Bad Request"); // not in the editor
    }
    let (_, near) = handle_api_usage(&st, &format!("by=size&path={address}/gone/deeper"));
    assert_eq!(near, sub.replace("\"moved\":false", "\"moved\":true"));
    let (_, near) = handle_api_usage(&st, "path=/nowhere");
    assert!(
        near.contains("\"is_top\":true") && near.contains("\"moved\":true"),
        "{near}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hidden_files_do_not_affect_match_count_or_crowd_out_visible_hits() {
    use std::os::unix::fs::PermissionsExt;
    if crate::security::is_running_as_root() {
        return; // root bypasses directory permissions
    }
    let base = std::env::temp_dir().join(format!("flocate-count-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (open, hidden) = (base.join("root/open"), base.join("root/hidden"));
    fs::create_dir_all(&open).unwrap();
    fs::create_dir_all(&hidden).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
    // The visible file ranks below more than WEB_TOP_K exact hidden matches.
    fs::write(open.join("my-long-zebra-notes-archive.txt"), "").unwrap();
    for i in 0..=WEB_TOP_K {
        let dir = hidden.join(i.to_string());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("zebra"), "").unwrap();
    }
    let cfg = RuntimeConfig::resolve(
        Some(base.join("index.floc")),
        vec![base.join("root")],
        Some(2),
    );
    update_index(&cfg, true).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();

    let shared = IndexFile::open(&base.join("index.floc")).unwrap();
    let secret_id = shared
        .entries()
        .iter()
        .position(|e| shared.entry_name(e) == Some(b"zebra"))
        .unwrap() as u32;
    let st = WebState::new(
        cfg,
        WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 7878,
            open_browser: false,
            no_check: true,
            is_system: true,
        },
        Some(Arc::new(shared)),
        None,
        "test-token".into(),
    );
    let res = handle_api_search(&st, &parse_query_params("q=zebra"));
    let id = format!("index=1&id={}", encode_hit_id(SOURCE_SHARED, secret_id));
    let (preview_code, _) = handle_api_preview(&st, &parse_query_params(&id));
    let (open_code, _) = handle_api_open(&st, &id);
    let (reindex_code, _) = handle_api_reindex(&st);
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
    let _ = fs::remove_dir_all(&base);

    assert_eq!(
        [preview_code, open_code, reindex_code],
        ["403 Forbidden"; 3]
    );
    assert!(res.contains("\"total_matches\":1,"), "res: {res}");
    assert!(
        res.contains("my-long-zebra-notes-archive.txt"),
        "res: {res}"
    );
}

#[test]
fn web_api_stats_search_grep_preview_and_reindex() {
    let base = std::env::temp_dir().join(format!("flocate-web-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let root = base.join("root");
    let db = base.join("index.floc");
    fs::create_dir_all(root.join("etc/nginx")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        root.join("etc/nginx/nginx.conf"),
        "events {}\nhttp {\n    listen 8080;\n}\n",
    )
    .unwrap();

    let mut cfg = RuntimeConfig::resolve(Some(db.clone()), vec![root.clone()], Some(2));
    cfg.is_root = false; // root may not open files
    let st = WebState::new(
        cfg,
        WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 7878,
            open_browser: false,
            no_check: false,
            is_system: false,
        },
        None,
        None,
        "test-token".into(),
    );

    // Before indexing: ready=false
    assert!(handle_api_stats(&st).contains("\"ready\":false"));

    // Reindex via API
    let (code, body) = handle_api_reindex(&st);
    assert_eq!(code, "200 OK");
    assert!(body.contains("\"ok\":true"), "body: {body}");

    // Stats now ready=true
    let stats = handle_api_stats(&st);
    assert!(stats.contains("\"ready\":true"), "stats: {stats}");

    // Filename typo search
    let res = handle_api_search(&st, &parse_query_params("q=ngnix&type=conf&mode=typo"));
    assert!(res.contains("nginx.conf"), "res: {res}");

    // Content grep search via `/listen 8080`
    let grep_res = handle_api_search(&st, &parse_query_params("q=@conf+%2Flisten+8080"));
    assert!(grep_res.contains("\"is_grep\":true"), "grep: {grep_res}");
    assert!(grep_res.contains("\"line_no\":3"), "grep: {grep_res}");

    // Preview entry with focus line
    let (number, set) = st.current().unwrap();
    let idx = set.index(SOURCE_OWN).unwrap();
    let entry_id = idx
        .entries()
        .iter()
        .position(|e| idx.entry_name(e) == Some(b"nginx.conf"))
        .unwrap();
    let (pcode, pbody) = handle_api_preview(
        &st,
        &parse_query_params(&format!(
            "index={number}&id={entry_id}&line=3&q=@conf+%2Flisten"
        )),
    );
    assert_eq!(pcode, "200 OK");
    assert!(pbody.contains("\"first_line\":1,"), "preview: {pbody}");
    assert!(pbody.contains("\"matches\":[3]"), "preview: {pbody}");
    assert!(pbody.contains("listen 8080;"), "preview: {pbody}");

    // Open endpoint rejects missing id and directories, and opens regular files
    let (mcode, _) = handle_api_open(&st, "index=2");
    assert_eq!(mcode, "400 Bad Request");

    let dir_id = idx
        .entries()
        .iter()
        .position(|e| idx.entry_name(e) == Some(b"nginx"))
        .unwrap();
    let (dcode, dbody) = handle_api_open(&st, &format!("index={number}&id={dir_id}"));
    assert_eq!(dcode, "400 Bad Request");
    assert!(dbody.contains("Only files"), "dir open: {dbody}");

    let mut open_cfg = RuntimeConfig::resolve(Some(db.clone()), vec![root.clone()], Some(2));
    open_cfg.editor.gui = Some("true".to_string());
    open_cfg.is_root = false; // root may not open files
    let open_st = WebState::new(
        open_cfg,
        WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 7878,
            open_browser: false,
            no_check: false,
            is_system: false,
        },
        None,
        None,
        "test-token".into(),
    );
    let (ocode, obody) = handle_api_open(&open_st, &format!("index=1&id={entry_id}&line=3"));
    assert_eq!(ocode, "200 OK", "open file: {obody}");
    assert!(obody.contains("\"ok\":true"), "open file: {obody}");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn utf16_highlight_indices_match_non_ascii_filenames() {
    // "åäö_config.toml": 'å','ä','ö' are 2 UTF-8 bytes each (6 bytes) -> 3 UTF-16 code units.
    let name = "åäö_config.toml".as_bytes();
    let q = Query::parse_str("config");
    let marks = highlight_positions(name, &q.terms);
    let u16_indices = byte_marks_to_utf16_indices(name, &marks);
    // UTF-16 positions of "config" in "åäö_config.toml" are 4..10
    assert_eq!(u16_indices, vec![4, 5, 6, 7, 8, 9]);
}

#[test]
fn refuses_web_server_as_root() {
    let mut cfg = RuntimeConfig::resolve(None, vec![], Some(2));
    cfg.is_root = true;
    let res = run_web_server(
        cfg,
        WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 0,
            open_browser: false,
            no_check: false,
            is_system: false,
        },
        None,
        None,
    );
    assert!(res.is_err());
    assert!(res.unwrap_err().contains("root"));
}

#[test]
fn preview_sends_parts_of_long_files_and_all_matches() {
    let base = std::env::temp_dir().join(format!("flocate-webprev-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("root")).unwrap();
    let body: String = (1..=2000)
        .map(|i| {
            if [7, 1200, 1990].contains(&i) {
                format!("Root {i}\n")
            } else {
                format!("line {i}\n")
            }
        })
        .collect();
    fs::write(base.join("root/big.conf"), body).unwrap();
    let cfg = RuntimeConfig::resolve(Some(base.join("i.floc")), vec![base.join("root")], Some(1));
    crate::index::walker::build_full_index(&cfg).unwrap();
    let opts = WebServerOptions {
        bind: "127.0.0.1".into(),
        port: 0,
        open_browser: false,
        no_check: false,
        is_system: false,
    };
    let st = WebState::new(cfg, opts, None, None, "token".into());
    let set = st.current_set().unwrap();
    let idx = set.index(SOURCE_OWN).unwrap();
    let id = idx
        .entries()
        .iter()
        .position(|e| idx.entry_name(e) == Some(b"big.conf"))
        .unwrap();
    let get = |rest: &str| {
        handle_api_preview(&st, &parse_query_params(&format!("index=1&id={id}{rest}"))).1
    };

    let first = get("&q=big+%2Froot");
    assert!(first.contains("\"matches\":[7,1200,1990]") && first.contains("\"first_line\":1,"));
    assert!(first.contains("\"line 500\"") && !first.contains("\"line 501\""));
    let jump = get("&q=big+%2Froot&line=1200");
    assert!(jump.contains("\"Root 1200\"") && jump.contains("\"first_line\":951,"));
    let more = get("&q=big+%2Froot&from=1801");
    assert!(more.contains("\"line 2000\"") && more.contains("\"line_count\":2000"));
    // Without a content search, and beyond the end.
    assert!(get("&q=big").contains("\"matches\":[]"));
    assert!(get(&format!("&from={}", usize::MAX)).contains("\"lines\":[]"));
    assert!(get(&format!("&line={}", usize::MAX)).contains("\"line 2000\""));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn results_still_refer_to_the_same_file_after_an_update() {
    let base = std::env::temp_dir().join(format!("flocate-webids-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("root")).unwrap();
    fs::write(base.join("root/m.txt"), "the right one\n").unwrap();
    let cfg = RuntimeConfig::resolve(Some(base.join("i.floc")), vec![base.join("root")], Some(1));
    crate::index::walker::build_full_index(&cfg).unwrap();
    let opts = WebServerOptions {
        bind: "127.0.0.1".into(),
        port: 0,
        open_browser: false,
        no_check: false,
        is_system: false,
    };
    let st = WebState::new(cfg.clone(), opts, None, None, "token".into());
    let (number, set) = st.current().unwrap();
    let idx = set.index(SOURCE_OWN).unwrap();
    let id = idx
        .entries()
        .iter()
        .position(|e| idx.entry_name(e) == Some(b"m.txt"))
        .unwrap();
    let preview =
        || handle_api_preview(&st, &parse_query_params(&format!("index={number}&id={id}")));

    // Another program updates the index, and the ids move.
    for i in 0..KEPT_SETS {
        fs::write(base.join(format!("root/a{i}.txt")), "a wrong one\n").unwrap();
        crate::index::walker::build_full_index(&cfg).unwrap();
        let search = handle_api_search(&st, &parse_query_params("q=m.txt&mode=exact"));
        assert!(
            search.contains(&format!("\"index\":{}", number + 1 + i as u64)),
            "{search}"
        );
        assert!(preview().1.contains("the right one"));
    }
    fs::write(base.join("root/b.txt"), "").unwrap();
    crate::index::walker::build_full_index(&cfg).unwrap();
    st.current().unwrap();
    assert_eq!(preview().0, "410 Gone");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn refuses_non_loopback_bind() {
    let mut cfg = RuntimeConfig::resolve(None, vec![], Some(2));
    cfg.is_root = false;
    let res = run_web_server(
        cfg,
        WebServerOptions {
            bind: "0.0.0.0".into(),
            port: 0,
            open_browser: false,
            no_check: false,
            is_system: false,
        },
        None,
        None,
    );
    assert!(res.is_err());
    assert!(res.unwrap_err().contains("non-loopback"));
}
