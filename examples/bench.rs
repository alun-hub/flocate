use std::time::Instant;

use flocate::classify::TypeFlags;
use flocate::index::format::{IndexBuilder, IndexFile, NO_CHILD_DIR, NO_PARENT};
use flocate::search::query::Query;
use flocate::search::ranker::{SearchContext, search_index};

/// Synthetic benchmark measuring index size, prefilter rejection rate, and search latency
/// at 500k, 1M, and 2M entries.
fn main() {
    for &target_entries in &[500_000usize, 1_000_000usize, 2_000_000usize] {
        run_scale(target_entries);
    }
}

fn run_scale(target_entries: usize) {
    let build_start = Instant::now();
    let (idx, naive_full_path_bytes) = build_synthetic_index(target_entries);
    let build_ms = build_start.elapsed().as_millis();

    let index_bytes = idx.file_len();
    let ratio = naive_full_path_bytes as f64 / index_bytes as f64;

    println!("================================================================");
    println!(
        "Skala: {} poster i {} kataloger (byggtid: {} ms)",
        idx.header().entry_count,
        idx.header().dir_count,
        build_ms
    );
    println!(
        "Indexstorlek: {:.2} MiB | Naiv full-path-lista (utan metadata): {:.2} MiB | Faktor: {:.2}x",
        index_bytes as f64 / (1024.0 * 1024.0),
        naive_full_path_bytes as f64 / (1024.0 * 1024.0),
        ratio
    );

    let ctx = SearchContext {
        cwd: Some(b"/home/alun/projects/flocate".to_vec()),
        home: Some(b"/home/alun".to_vec()),
        now_ns: 1_760_000_000i64 * 1_000_000_000,
    };

    let queries = [
        "ngnix",
        "etc ngnix conf",
        "minfil",
        "MyConfig",
        "ssl @lib",
        "documnt",
        "cargo @conf",
    ];

    let mut path_buf = Vec::new();
    for q_str in queries {
        let q = Query::parse_str(q_str);
        let t0 = Instant::now();
        let (hits, stats) = search_index(&idx, &q, &ctx);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let rejected_pct =
            (1.0 - (stats.prefilter_passed as f64 / stats.total_entries.max(1) as f64)) * 100.0;

        let top1 = hits
            .first()
            .and_then(|h| {
                let e = &idx.entries()[h.entry_idx as usize];
                idx.full_path_into(e, &mut path_buf)?;
                Some(String::from_utf8_lossy(&path_buf).into_owned())
            })
            .unwrap_or_else(|| "<ingen träff>".to_string());

        println!(
            "  [{:<15}] {:6.2} ms | prefilter avvisade {:5.2}% | {:6} träffar | #1: {}",
            q_str, elapsed_ms, rejected_pct, stats.total_matches, top1
        );
    }
}

fn build_synthetic_index(target_entries: usize) -> (IndexFile, usize) {
    let now_ns = 1_760_000_000i64 * 1_000_000_000;
    let mut b = IndexBuilder::new(vec![b"/".to_vec()], 1_760_000_000, 0x1234);

    let mut naive_bytes = 0usize;

    let d_root = b
        .add_dir(b"/", NO_PARENT, 1, 1, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_etc = b
        .add_dir(b"/etc", d_root, 1, 2, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_etc_ng = b
        .add_dir(b"/etc/nginx", d_etc, 1, 3, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_lib = b
        .add_dir(b"/usr/lib64", d_root, 1, 4, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_home = b
        .add_dir(b"/home/alun", d_root, 1, 5, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_docs = b
        .add_dir(b"/home/alun/Documents", d_home, 1, 6, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_proj = b
        .add_dir(
            b"/home/alun/projects/flocate",
            d_home,
            1,
            7,
            now_ns,
            now_ns,
            0,
            0,
        )
        .unwrap();

    // Plant realistic anchor files
    let anchors: &[(u32, &[u8], u16)] = &[
        (d_etc_ng, b"nginx.conf", TypeFlags::CONF.bits()),
        (d_lib, b"libssl.so.3", TypeFlags::LIB.bits()),
        (d_docs, b"Min Fil.pdf", TypeFlags::DOC.bits()),
        (d_docs, b"Document 2026.pdf", TypeFlags::DOC.bits()),
        (d_proj, b"MyConfigFile.rs", TypeFlags::CODE.bits()),
        (d_proj, b"Cargo.toml", TypeFlags::CONF.bits()),
    ];
    for &(did, name, flags) in anchors {
        b.add_entry(did, NO_CHILD_DIR, name, flags, now_ns, 4096)
            .unwrap();
        naive_bytes += b.dirs[did as usize].path_len as usize + 1 + name.len() + 1;
    }

    // Generate realistic tree (~20 entries per directory -> 25k-100k dirs)
    let base_prefixes = [
        "/usr/share/doc/package",
        "/usr/lib/python3.13/site-packages/module",
        "/usr/include/linux/subsystem",
        "/home/alun/projects/workspace/crates",
        "/home/alun/.cache/thumbnails/large",
        "/home/alun/projects/web/node_modules/pkg",
        "/var/lib/rpm/metadata/repo",
    ];
    let exts: &[(&str, u16)] = &[
        ("rs", TypeFlags::CODE.bits()),
        ("py", TypeFlags::SCRIPT.bits()),
        ("c", TypeFlags::CODE.bits()),
        ("h", TypeFlags::CODE.bits()),
        ("conf", TypeFlags::CONF.bits()),
        ("toml", TypeFlags::CONF.bits()),
        ("md", TypeFlags::DOC.bits()),
        ("txt", TypeFlags::DOC.bits()),
        ("so.1", TypeFlags::LIB.bits()),
        ("log", TypeFlags::LOG.bits()),
        ("json", TypeFlags::CONF.bits()),
        ("png", TypeFlags::MEDIA.bits()),
    ];
    let stems = [
        "handler", "parser", "widget", "buffer", "client", "server", "schema", "driver", "kernel",
        "socket", "stream", "worker", "helper", "module", "render", "layout", "metric", "router",
        "filter", "walker",
    ];

    let entries_per_dir = 20usize;
    let remaining = target_entries.saturating_sub(anchors.len());
    let num_dirs = remaining.div_ceil(entries_per_dir);

    let mut created = anchors.len();
    for i in 0..num_dirs {
        let prefix = base_prefixes[i % base_prefixes.len()];
        let noise = if prefix.contains("node_modules") {
            3
        } else if prefix.contains(".cache") {
            2
        } else {
            0
        };
        let dir_path = format!(
            "{prefix}_{:03}/sub_{:04}/component_{:02}",
            i % 97,
            i / 97,
            i % 17
        );
        let dir_id = b
            .add_dir(
                dir_path.as_bytes(),
                d_root,
                1,
                1000 + i as u64,
                now_ns - ((i as i64 % 365) * 86_400 * 1_000_000_000),
                now_ns,
                noise,
                0,
            )
            .unwrap();

        for j in 0..entries_per_dir {
            if created >= target_entries {
                break;
            }
            let stem = stems[(i + j) % stems.len()];
            let (ext, tf) = exts[(i * 7 + j) % exts.len()];
            let name = format!("{stem}_{:02}_{:04}.{ext}", j, (i * 13 + j) % 9973);
            b.add_entry(
                dir_id,
                NO_CHILD_DIR,
                name.as_bytes(),
                tf,
                now_ns - ((j as i64) * 3_600 * 1_000_000_000),
                1024 + (j as u64 * 128),
            )
            .unwrap();
            naive_bytes += dir_path.len() + 1 + name.len() + 1;
            created += 1;
        }
    }

    let bytes = b.serialize().unwrap();
    let idx = IndexFile::from_bytes(bytes).unwrap();
    (idx, naive_bytes)
}
