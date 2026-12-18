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
    assert_eq!(upd.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&upd.stderr));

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
    assert!(hit_out.contains("etc/nginx/nginx.conf"), "stdout: {hit_out}");

    // Content grep (`-g`) -> exit code 0
    let grep_hit = Command::new(flocate_bin())
        .args(["--db", db.to_str().unwrap(), "@conf", "-g", "worker_processes"])
        .output()
        .unwrap();
    assert_eq!(grep_hit.status.code(), Some(0));
    let grep_out = String::from_utf8_lossy(&grep_hit.stdout);
    assert!(grep_out.contains("etc/nginx/nginx.conf"), "stdout: {grep_out}");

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
        .args(["--update", "--root", root.to_str().unwrap(), "--db", "relative.floc"])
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
