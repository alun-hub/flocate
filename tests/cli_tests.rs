use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static CLI_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let seq = CLI_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("flocate-cli-{name}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn flocate_bin() -> &'static str {
    env!("CARGO_BIN_EXE_flocate")
}

#[test]
fn root_without_db_exits_with_code_2() {
    let out = Command::new(flocate_bin())
        .args(["--update", "--root", "/tmp"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--db"), "stderr was: {stderr}");
}

#[test]
fn cli_update_stats_search_and_exit_codes() {
    let dir = temp_dir("flow");
    let root = dir.join("root");
    let db = dir.join("index.floc");
    fs::create_dir_all(root.join("etc/nginx")).unwrap();
    File::create(root.join("etc/nginx/nginx.conf"))
        .unwrap()
        .write_all(b"worker_processes 1;")
        .unwrap();

    // Update
    let upd = Command::new(flocate_bin())
        .args([
            "--update",
            "--root",
            root.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        upd.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&upd.stderr)
    );

    // Stats
    let stats = Command::new(flocate_bin())
        .args(["--stats", "--db", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(stats.status.code(), Some(0));
    let stats_out = String::from_utf8_lossy(&stats.stdout);
    assert!(stats_out.contains("Entries:"), "stdout: {stats_out}");

    // Match -> exit code 0
    let hit = Command::new(flocate_bin())
        .args(["--db", db.to_str().unwrap(), "ngnix", "@conf"])
        .output()
        .unwrap();
    assert_eq!(hit.status.code(), Some(0));
    let hit_out = String::from_utf8_lossy(&hit.stdout);
    assert!(
        hit_out.contains("etc/nginx/nginx.conf"),
        "stdout: {hit_out}"
    );

    // Content grep (`-g`) -> exit code 0
    let grep_hit = Command::new(flocate_bin())
        .args([
            "--db",
            db.to_str().unwrap(),
            "@conf",
            "-g",
            "worker_processes",
        ])
        .output()
        .unwrap();
    assert_eq!(grep_hit.status.code(), Some(0));
    let grep_out = String::from_utf8_lossy(&grep_hit.stdout);
    assert!(
        grep_out.contains("etc/nginx/nginx.conf"),
        "stdout: {grep_out}"
    );

    // Every matching line, in the format of `grep -n`
    let conf = root.join("etc/nginx/nginx.conf");
    fs::write(
        &conf,
        "listen 80;\n# no\n\tLISTEN\t443; \x1b[1m\r\nlisten 8080",
    )
    .unwrap();
    let all = |extra: &[&str]| {
        let out = Command::new(flocate_bin())
            .args(["--db", db.to_str().unwrap(), "@conf", "-g", "listen"])
            .args(extra)
            .output()
            .unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    let path = conf.display();
    assert_eq!(all(&[]), (Some(0), format!("{path}\n")));
    assert_eq!(
        all(&["--all-matches", "-n", "1"]),
        (
            Some(0),
            format!("{path}:1:listen 80;\n{path}:3:\tLISTEN\t443; \x1b[1m\n{path}:4:listen 8080\n")
        )
    );
    assert!(
        all(&["--all-matches", "-0"])
            .1
            .starts_with(&format!("{path}\x001:listen 80;\n"))
    );
    // Wildcards, also in exclusions, and counting
    fs::write(root.join("etc/nginx/nginx.conf.bak"), "x").unwrap();
    let found = |args: &[&str]| {
        let mut cmd = Command::new(flocate_bin());
        cmd.args([
            "--update",
            "--root",
            root.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ]);
        assert!(cmd.output().unwrap().status.success());
        let out = Command::new(flocate_bin())
            .args(["--db", db.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    assert_eq!(found(&["*.conf"]), (Some(0), format!("{path}\n")));
    assert_eq!(
        found(&["nginx.*", "!*.bak"]),
        (Some(0), format!("{path}\n"))
    );
    assert_eq!(found(&["nginx.*", "!etc*"]), (Some(1), String::new()));
    assert_eq!(found(&["nginx.*", "--count"]), (Some(0), "2\n".to_string()));
    assert_eq!(
        found(&["nginx.*", "-c", "-n", "1"]),
        (Some(0), "1\n".to_string())
    );
    assert_eq!(
        found(&["nginx", "-c", "-g", "listen"]),
        (Some(0), "1\n".to_string())
    );
    assert_eq!(found(&["*.none", "-c"]), (Some(1), "0\n".to_string()));
    let no_grep = Command::new(flocate_bin())
        .args(["nginx", "--all-matches"])
        .output()
        .unwrap();
    assert_eq!(no_grep.status.code(), Some(2));

    // No match -> exit code 1
    let miss = Command::new(flocate_bin())
        .args(["--db", db.to_str().unwrap(), "zzzz_nonexistent_file_xyz"])
        .output()
        .unwrap();
    assert_eq!(miss.status.code(), Some(1));

    // Missing db -> exit code 2
    let missing_db = Command::new(flocate_bin())
        .args(["--db", dir.join("missing.floc").to_str().unwrap(), "ngnix"])
        .output()
        .unwrap();
    assert_eq!(missing_db.status.code(), Some(2));

    // `--web-if-enabled` with default config (enabled=false) exits cleanly with 0
    let cfg_file = dir.join("disabled_web.toml");
    fs::write(&cfg_file, "[web]\nenabled = false\n").unwrap();
    let web_off = Command::new(flocate_bin())
        .args(["--web-if-enabled", "--config", cfg_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(web_off.status.code(), Some(0));

    // Bare relative `--db` filename (where `parent()` is `""`) works cleanly
    let rel_upd = Command::new(flocate_bin())
        .current_dir(&dir)
        .args([
            "--update",
            "--root",
            root.to_str().unwrap(),
            "--db",
            "relative.floc",
        ])
        .output()
        .unwrap();
    assert_eq!(
        rel_upd.status.code(),
        Some(0),
        "relative --db stderr: {}",
        String::from_utf8_lossy(&rel_upd.stderr)
    );
    assert!(dir.join("relative.floc").exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn disk_usage_lists_the_largest_first_and_old_indexes_are_rebuilt() {
    let dir = temp_dir("du");
    let (root, db) = (dir.join("root"), dir.join("index.floc"));
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/big"), vec![1; 5000]).unwrap();
    fs::write(root.join("small"), vec![1; 70]).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(flocate_bin())
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    };
    let update = ["--update", "--root", root.to_str().unwrap()];
    assert_eq!(run(&update).0, Some(0));

    let full = fs::canonicalize(&root).unwrap();
    let full = full.to_str().unwrap();
    let expected = format!("5000\t{full}/sub\n70\t{full}/small\n");
    assert_eq!(run(&["--du", "--apparent-size"]).1, expected);
    assert_eq!(run(&["--apparent-size", "--du", full]).1, expected);
    assert_eq!(run(&["--du", full, "-n", "1"]).1.lines().count(), 1);
    let (code, _, err) = run(&["--du", "/"]);
    assert!(code == Some(2) && err.contains("not in the index"), "{err}");

    // An index from before the space on the disk was stored.
    let mut bytes = fs::read(&db).unwrap();
    bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
    fs::write(&db, bytes).unwrap();
    let (code, _, err) = run(&["--du"]);
    assert!(code == Some(2) && err.contains("flocate --update"), "{err}");
    assert!(run(&update).2.contains("previous index incompatible"));
    assert_eq!(run(&["--du", "--apparent-size"]).1, expected);

    // Nothing may be left out when a program reads the output.
    fs::create_dir(root.join("many")).unwrap();
    for i in 0..1200 {
        File::create(root.join(format!("many/{i}"))).unwrap();
    }
    assert_eq!(run(&update).0, Some(0));
    let many = format!("{full}/many");
    assert_eq!(run(&["--du", &many]).1.lines().count(), 1200);
    assert_eq!(run(&["--du", &many, "-n", "1100"]).1.lines().count(), 1100);
    let _ = fs::remove_dir_all(&dir);
}
