use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};

use flocate::classify::TypeFlags;
use flocate::config::{APP_VERSION, RuntimeConfig};
use flocate::index::format::{DIR_FLAG_UNCERTAIN, IndexError, IndexFile};
use flocate::index::walker::{UpdateReason, update_index};
use flocate::krunner::run_krunner;
use flocate::output::{
    OutputOptions, format_bytes, format_timestamp_local, sanitize_for_terminal,
    stdin_and_stdout_are_tty, stdout_is_tty, write_content_hits, write_hits,
};
use flocate::search::content::DEFAULT_MAX_GREP_FILE_SIZE;
use flocate::search::filter::SortOrder;
use flocate::search::matcher::MatchMode;
use flocate::search::query::Query;
use flocate::search::ranker::SearchContext;
use flocate::search::set::IndexSet;
use flocate::security::{
    SYSTEM_DB_PATH, drop_privileges_permanently, is_dir_chain_accessible_path, is_running_as_root,
    visible_dirs,
};
use flocate::system_index::{SystemIndexWatcher, open_system_index_and_drop};
use flocate::tui::{TuiOptions, run_tui, write_selected_path};
use flocate::usage::{Measure, write_usage};
use flocate::web::{WebServerOptions, run_web_server};

#[derive(Parser, Debug)]
#[command(
    name = "flocate",
    version = APP_VERSION,
    about = "Fast fuzzy filesystem locator with typo tolerance and file type classification"
)]
struct Cli {
    /// Update the search index
    #[arg(long)]
    update: bool,

    /// Force a full reindex (used with --update)
    #[arg(long)]
    full: bool,

    /// Custom root directories for a standalone index (requires --db)
    #[arg(long = "root", value_name = "PATH")]
    roots: Vec<PathBuf>,

    /// Path to config file (default: ~/.config/flocate/config.toml or /etc/flocate/config.toml)
    #[arg(long = "config", value_name = "PATH")]
    config: Option<PathBuf>,

    /// Search only the shared root-built system index (/var/cache/flocate/index.floc)
    #[arg(long)]
    system: bool,

    /// Search only your own index, not the shared system index
    #[arg(long, conflicts_with = "system")]
    user: bool,

    /// Generate shell completion script (bash, zsh, fish) and print to stdout
    #[arg(long = "completions", value_name = "SHELL")]
    completions: Option<Shell>,

    /// Path to index file
    #[arg(long = "db", value_name = "PATH")]
    db: Option<PathBuf>,

    /// Number of parallel threads during indexing
    #[arg(long, value_name = "N")]
    threads: Option<usize>,

    /// Show index statistics
    #[arg(long)]
    stats: bool,

    /// Show what takes up the most space in a directory, or in everything that is indexed (with -i: in the TUI)
    #[arg(
        long = "du",
        value_name = "DIR",
        num_args = 0..=1,
        conflicts_with_all = [
            "query", "types", "dir", "mode", "changed", "size", "sort", "grep", "excludes", "count",
            "print0", "update", "stats", "web", "web_if_enabled",
        ]
    )]
    du: Option<Option<PathBuf>>,

    /// With --du, go by the sizes of the files instead of the space they take on the disk
    #[arg(long, requires = "du")]
    apparent_size: bool,

    /// Filter by file type (e.g. conf, bin, lib, dir — comma-separated)
    #[arg(short = 't', long = "type", value_name = "TYPES")]
    types: Vec<String>,

    /// Restrict search to a directory (absolute prefix or substring)
    #[arg(short = 'd', long = "dir", value_name = "DIR")]
    dir: Option<String>,

    /// Match mode: exact (whole name), substring, fuzzy (letters in order, with gaps) or broad (also misspelled; default)
    #[arg(short = 'm', long = "mode", value_name = "MODE")]
    mode: Option<String>,

    /// Only files changed in a period, e.g. 7d (the last 7 days), today, 2026-12-01 or 2026-12-01..2026-12-24
    #[arg(long, value_name = "WHEN", allow_hyphen_values = true)]
    changed: Option<String>,

    /// Only files of a size, e.g. 100M (at least), ..10K (at most) or 1M..1G
    #[arg(long, value_name = "SIZE", allow_hyphen_values = true)]
    size: Option<String>,

    /// Order of the results: best (best match; default), changed (last changed first) or size (largest first)
    #[arg(long, value_name = "ORDER")]
    sort: Option<String>,

    /// Search text inside matching files (skips binaries, media, archives, and >2 MiB files)
    #[arg(short = 'g', long = "grep", value_name = "TEXT")]
    grep: Option<String>,

    /// With --grep, show every matching line instead of the first one in each file (path:line:text when piped)
    #[arg(long, requires = "grep", conflicts_with_all = ["interactive", "web"])]
    all_matches: bool,

    /// Exclude paths or filenames containing this pattern
    #[arg(long = "exclude", value_name = "PATTERN")]
    excludes: Vec<String>,

    /// Maximum number of files to show (default 25 in TTY, unlimited when piped)
    #[arg(short = 'n', long = "limit", value_name = "N")]
    limit: Option<usize>,

    /// Print only the number of files found
    #[arg(short = 'c', long, conflicts_with_all = ["interactive", "web", "all_matches"])]
    count: bool,

    /// NUL-separated raw output for scripts (xargs -0)
    #[arg(short = '0', long = "print0")]
    print0: bool,

    /// Print plain paths without colors or badges
    #[arg(long)]
    plain: bool,

    /// Skip lstat existence checks before displaying results
    #[arg(long = "no-check")]
    no_check: bool,

    /// Launch interactive TUI (draws on /dev/tty, writes selected path to stdout)
    #[arg(short = 'i', long = "interactive")]
    interactive: bool,

    /// Start the local Web UI server on 127.0.0.1 (configurable via [web] in config.toml)
    #[arg(long)]
    web: bool,

    /// Start the Web UI only if `[web] enabled = true` in config.toml (for systemd services)
    #[arg(long = "web-if-enabled")]
    web_if_enabled: bool,

    /// Override bind address for --web (default: 127.0.0.1)
    #[arg(long, value_name = "ADDR")]
    bind: Option<String>,

    /// Override listen port for --web (default: 7878)
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,

    /// Open the Web UI in the default browser when starting --web
    #[arg(long)]
    open: bool,

    /// Answer searches from KRunner and the KDE application launcher (started by D-Bus when needed)
    #[arg(long, conflicts_with_all = ["query", "update", "stats", "web", "web_if_enabled", "interactive", "du", "system"])]
    krunner: bool,

    /// Search terms, inline filters (@conf, !bak), or quoted phrases ("my file")
    #[arg(value_name = "QUERY")]
    query: Vec<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    // Handle shell completion generation first (always drop any elevated privileges immediately).
    if let Some(shell) = cli.completions {
        if let Err(msg) = drop_privileges_permanently() {
            eprintln!("flocate: {msg}");
            return ExitCode::from(2);
        }
        let mut cmd = Cli::command();
        generate(shell, &mut cmd, "flocate", &mut io::stdout());
        return ExitCode::SUCCESS;
    }

    // Security boundary: if the shared system index may be searched, open ONLY the hardcoded
    // system index path and permanently drop any elevated GID immediately.
    // For all other operations, drop privileges immediately before touching any files.
    let reading = !cli.update;
    // Only programs that keep running need to notice a newer system index.
    let watch = !cli.stats
        && (cli.web
            || cli.web_if_enabled
            || cli.krunner
            || cli.interactive
            || (cli.query.is_empty() && cli.du.is_none()));
    let mut system_watcher = None;
    let mut system_index_error: Option<IndexError> = None;
    let system_index: Option<Arc<IndexFile>> = if cli.system && reading {
        if cli.db.is_some() {
            let _ = drop_privileges_permanently();
            eprintln!("flocate: --system cannot be combined with --db.");
            return ExitCode::from(2);
        }
        let (opened, watcher) = open_system_index_and_drop(watch);
        system_watcher = watcher;
        match opened {
            Ok(idx) => Some(Arc::new(idx)),
            Err(e) => {
                eprintln!("flocate: {e}");
                return ExitCode::from(2);
            }
        }
    } else if reading && !cli.user && cli.db.is_none() && !is_running_as_root() {
        // Searched in addition to the user's own index. It is optional, so a missing or
        // private system index is not an error as long as the user has an index.
        let (opened, watcher) = open_system_index_and_drop(watch);
        system_watcher = watcher;
        match opened {
            Ok(idx) => Some(Arc::new(idx)),
            Err(e) => {
                system_index_error = Some(e);
                None
            }
        }
    } else {
        if let Err(msg) = drop_privileges_permanently() {
            eprintln!("flocate: {msg}");
            return ExitCode::from(2);
        }
        if cli.system && cli.update && !is_running_as_root() {
            eprintln!("flocate: --update with --system requires root privileges.");
            return ExitCode::from(2);
        }
        None
    };

    // `--root` requires `--db` so the default index is never overwritten by mistake.
    if !cli.roots.is_empty() && cli.db.is_none() {
        eprintln!(
            "flocate: --root requires --db so the default index is never overwritten accidentally."
        );
        return ExitCode::from(2);
    }

    let cfg = match RuntimeConfig::load(
        cli.config.clone(),
        cli.db.clone(),
        cli.roots.clone(),
        cli.threads,
    ) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("flocate: {msg}");
            return ExitCode::from(2);
        }
    };

    if cli.update {
        return run_update(&cfg, cli.full);
    }

    if cli.stats {
        return run_stats(&cfg, &cli, system_index.as_deref(), system_index_error);
    }

    if cli.web || cli.web_if_enabled {
        if cli.web_if_enabled && !cli.web && !cfg.web.enabled {
            eprintln!(
                "flocate: Web UI is disabled in config.toml ([web] enabled = false). Exiting."
            );
            return ExitCode::SUCCESS;
        }
        let web_opts = WebServerOptions {
            bind: cli.bind.unwrap_or_else(|| cfg.web.bind.clone()),
            port: cli.port.unwrap_or(cfg.web.port),
            open_browser: cli.open || cfg.web.open_browser,
            no_check: cli.no_check,
            is_system: cli.system,
        };
        return match run_web_server(cfg, web_opts, system_index, system_watcher) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("flocate: {msg}");
                ExitCode::from(2)
            }
        };
    }

    if cli.krunner {
        return match run_krunner(&cfg, system_index, system_watcher) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("flocate: {msg}");
                ExitCode::from(2)
            }
        };
    }

    let match_mode = match cli.mode.as_deref() {
        Some(m) => match MatchMode::from_name(m) {
            Some(parsed) => parsed,
            None => {
                eprintln!(
                    "flocate: unknown match mode '{m}'. Available: exact, substring, fuzzy, or typo/broad."
                );
                return ExitCode::from(2);
            }
        },
        None => MatchMode::Typo,
    };

    let mut query = match Query::from_cli(&cli.query, &cli.types, &cli.excludes, cli.dir.as_deref())
    {
        Ok(q) => q,
        Err(msg) => {
            eprintln!("flocate: {msg}");
            return ExitCode::from(2);
        }
    };
    query.match_mode = match_mode;
    let filters = cli
        .changed
        .as_deref()
        .map_or(Ok(()), |v| query.filter.add_changed(v));
    if let Err(msg) = filters.and_then(|()| {
        cli.size
            .as_deref()
            .map_or(Ok(()), |v| query.filter.add_size(v))
    }) {
        eprintln!("flocate: {msg}");
        return ExitCode::from(2);
    }
    if let Some(name) = cli.sort.as_deref() {
        let Some(sort) = SortOrder::from_name(name) else {
            eprintln!("flocate: unknown order '{name}'. Available: best, changed or size.");
            return ExitCode::from(2);
        };
        query.sort = sort;
    }
    if let Some(ref g) = cli.grep {
        let trimmed = g.trim();
        if !trimmed.is_empty() {
            query.content_query = Some(trimmed.to_string());
        }
    }

    let interactive =
        cli.interactive || (query.is_empty() && cli.du.is_none() && stdin_and_stdout_are_tty());
    if !interactive && query.is_empty() && cli.du.is_none() {
        let mut cmd = Cli::command();
        let _ = cmd.print_help();
        eprintln!();
        return ExitCode::from(2);
    }

    let set = match open_index_set(&cfg, &cli, system_index, system_index_error, interactive) {
        Ok(set) => set,
        Err(code) => return code,
    };
    if interactive {
        run_interactive(&cfg, &cli, &query, set, system_watcher)
    } else if let Some(dir) = &cli.du {
        run_usage(dir.as_deref(), &cli, &set)
    } else {
        run_search(&query, &cli, &set)
    }
}

/// Open the user's own index and combine it with `system_index`. If there is no index at all,
/// offer to build one when `interactive`.
fn open_index_set(
    cfg: &RuntimeConfig,
    cli: &Cli,
    system_index: Option<Arc<IndexFile>>,
    system_index_error: Option<IndexError>,
    interactive: bool,
) -> Result<IndexSet, ExitCode> {
    if cli.system {
        // Root may see everything, so the visibility filter would only cost time.
        return Ok(if is_running_as_root() {
            IndexSet::new(system_index, None)
        } else {
            IndexSet::new(None, system_index)
        });
    }
    // Absent or private system indexes are normal; a broken one is worth mentioning.
    match &system_index_error {
        None | Some(IndexError::NotFound(_)) => {}
        Some(IndexError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied => {}
        Some(e) => eprintln!("flocate: ignoring the system index: {e}"),
    }

    let own = match IndexFile::open(&cfg.db_path) {
        Ok(own) => Some(Arc::new(own)),
        Err(IndexError::NotFound(_)) if system_index.is_some() => None,
        Err(e) if system_index.is_some() => {
            eprintln!("flocate: ignoring your own index: {e}");
            None
        }
        Err(e @ IndexError::NotFound(_)) if interactive => {
            match prompt_initial_index_on_tty(cfg) {
                Ok(true) => {}
                Ok(false) => {
                    eprintln!(
                        "flocate: skipped initial indexing. Run `flocate --update` when ready."
                    );
                    return Err(ExitCode::from(1));
                }
                Err(()) => {
                    eprintln!("flocate: {e}");
                    return Err(ExitCode::from(2));
                }
            }
            if run_update(cfg, false) != ExitCode::SUCCESS {
                return Err(ExitCode::from(2));
            }
            match IndexFile::open(&cfg.db_path) {
                Ok(own) => Some(Arc::new(own)),
                Err(e) => {
                    eprintln!("flocate: {e}");
                    return Err(ExitCode::from(2));
                }
            }
        }
        Err(e) => {
            eprintln!("flocate: {e}");
            return Err(ExitCode::from(2));
        }
    };
    Ok(IndexSet::new(own, system_index))
}

fn run_interactive(
    cfg: &RuntimeConfig,
    cli: &Cli,
    base_query: &Query,
    set: IndexSet,
    system_watcher: Option<SystemIndexWatcher>,
) -> ExitCode {
    let mut initial_input = cli
        .query
        .iter()
        .map(|arg| {
            if arg.bytes().any(|b| b.is_ascii_whitespace()) {
                format!("\"{arg}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    for (name, value) in [("changed", &cli.changed), ("size", &cli.size)] {
        if let Some(value) = value {
            if !initial_input.is_empty() {
                initial_input.push(' ');
            }
            initial_input.push_str(&format!("{name}:{value}"));
        }
    }
    if let Some(ref g) = cli.grep {
        let trimmed = g.trim();
        if !trimmed.is_empty() {
            if !initial_input.is_empty() {
                initial_input.push(' ');
            }
            initial_input.push('/');
            initial_input.push_str(trimmed);
        }
    }

    // Keep CLI `-t`, `--exclude`, `-d` as base filters (inline `@type`/`!ex` stay in `initial_input`).
    let cli_only = Query::from_cli(&[], &cli.types, &cli.excludes, cli.dir.as_deref())
        .unwrap_or_else(|_| base_query.clone());

    let initial_usage = match &cli.du {
        None => None,
        Some(dir) => match usage_start(dir.as_deref(), &set) {
            Ok(path) => Some((path, usage_measure(cli))),
            Err(msg) => {
                eprintln!("flocate: {msg}");
                return ExitCode::from(2);
            }
        },
    };

    let opts = TuiOptions {
        initial_input,
        initial_mode: base_query.match_mode,
        initial_sort: base_query.sort,
        base_types: cli_only.type_filter,
        base_excludes: cli_only.excludes,
        base_dir: cli_only.dir_filter,
        no_check: cli.no_check,
        editor: cfg.editor.clone(),
        initial_usage,
        update_cfg: (!cli.system).then(|| cfg.clone()),
    };

    match run_tui(Arc::new(set), system_watcher, opts) {
        Ok(Some(path)) => match write_selected_path(&path, cli.print0) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("flocate: output error: {e}");
                ExitCode::from(2)
            }
        },
        Ok(None) => ExitCode::from(1),
        Err(msg) => {
            eprintln!("flocate: {msg}");
            ExitCode::from(2)
        }
    }
}

fn prompt_initial_index_on_tty(cfg: &RuntimeConfig) -> Result<bool, ()> {
    let mut tty_out = OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| ())?;
    let tty_in = OpenOptions::new()
        .read(true)
        .open("/dev/tty")
        .map_err(|_| ())?;

    let roots_display: Vec<String> = cfg.roots.iter().map(|r| r.display().to_string()).collect();
    let _ = writeln!(
        tty_out,
        "flocate: No index found at {}.",
        cfg.db_path.display()
    );
    let _ = write!(
        tty_out,
        "Build initial index for {} now? [Y/n] ",
        roots_display.join(", ")
    );
    let _ = tty_out.flush();

    let mut reader = BufReader::new(tty_in);
    let mut answer = String::new();
    let n = reader.read_line(&mut answer).map_err(|_| ())?;
    if n == 0 {
        return Ok(false);
    }
    let trimmed = answer.trim();
    Ok(trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("y")
        || trimmed.eq_ignore_ascii_case("yes"))
}

fn run_update(cfg: &RuntimeConfig, force_full: bool) -> ExitCode {
    match update_index(cfg, force_full) {
        Ok(stats) => {
            let mode_label = match stats.reason {
                UpdateReason::Incremental => format!(
                    "incremental ({} reused, {} rescanned)",
                    stats.reused_dirs, stats.rescanned_dirs
                ),
                UpdateReason::ForcedFull => "full (--full)".to_string(),
                UpdateReason::NoExistingIndex => "full (new index)".to_string(),
                UpdateReason::CorruptOrIncompatible => {
                    "full (previous index incompatible)".to_string()
                }
                UpdateReason::RulesChanged => "full (rules/roots changed)".to_string(),
            };
            eprintln!(
                "Indexed {} entries in {} directories [{}] ({}) in {} ms -> {}",
                stats.entry_count,
                stats.dir_count,
                mode_label,
                format_bytes(stats.file_bytes),
                stats.elapsed_ms,
                cfg.db_path.display()
            );
            if stats.skipped_dirs > 0 {
                eprintln!("Skipped {} unreadable directories.", stats.skipped_dirs);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("flocate: failed to build index: {e}");
            ExitCode::from(2)
        }
    }
}

fn run_stats(
    cfg: &RuntimeConfig,
    cli: &Cli,
    system_index: Option<&IndexFile>,
    system_index_error: Option<IndexError>,
) -> ExitCode {
    let own = (!cli.system).then(|| IndexFile::open(&cfg.db_path));
    match &own {
        Some(Ok(index)) => {
            let title = if cfg.is_root {
                "System index"
            } else {
                "Personal index"
            };
            print_index_stats(title, &cfg.db_path, index, None);
            if let Some(cp) = &cfg.config_path {
                println!("Config:      {}", cp.display());
            }
        }
        Some(Err(e)) if system_index.is_some() => println!("Personal index: {e}"),
        Some(Err(e)) => {
            eprintln!("flocate: {e}");
            return ExitCode::from(2);
        }
        None => {}
    }
    if let Some(index) = system_index {
        if own.is_some() {
            println!();
        }
        // Totals that included hidden files would reveal how many there are.
        let visible = (!is_running_as_root()).then(|| visible_dirs(index));
        let title = if visible.is_some() {
            "System index (what you may see)"
        } else {
            "System index"
        };
        print_index_stats(title, Path::new(SYSTEM_DB_PATH), index, visible.as_deref());
    } else if let Some(e) = system_index_error.filter(|e| {
        let private = matches!(e, IndexError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied);
        !private && !matches!(e, IndexError::NotFound(_))
    }) {
        eprintln!("flocate: ignoring the system index: {e}");
    }
    ExitCode::SUCCESS
}

/// Print a summary of `index`. With `visible`, only count directories and their entries for which it is
/// true.
fn print_index_stats(title: &str, path: &Path, index: &IndexFile, visible: Option<&[bool]>) {
    let is_visible = |dir: usize| visible.is_none_or(|v| v.get(dir).copied().unwrap_or(false));
    let types = [
        ("dir", TypeFlags::DIR),
        ("bin", TypeFlags::BIN),
        ("conf", TypeFlags::CONF),
        ("lib", TypeFlags::LIB),
        ("script", TypeFlags::SCRIPT),
        ("code", TypeFlags::CODE),
        ("doc", TypeFlags::DOC),
        ("link", TypeFlags::LINK),
    ];
    let mut per_type = [0u64; 8];
    let mut entries = 0u64;
    for e in index
        .entries()
        .iter()
        .filter(|e| is_visible(e.dir_id as usize))
    {
        entries += 1;
        for (count, (_, flag)) in per_type.iter_mut().zip(types) {
            *count += u64::from(TypeFlags(e.type_flags).contains(flag));
        }
    }
    let dirs: Vec<_> = index
        .dirs()
        .iter()
        .enumerate()
        .filter(|(d, _)| is_visible(*d))
        .map(|(_, dir)| dir)
        .collect();
    let uncertain = dirs
        .iter()
        .filter(|d| (d.flags & DIR_FLAG_UNCERTAIN) != 0)
        .count();
    let roots: Vec<String> = index
        .roots()
        .into_iter()
        .filter(|root| visible.is_none() || is_dir_chain_accessible_path(root))
        .map(sanitize_for_terminal)
        .collect();
    let per_type: Vec<String> = per_type
        .iter()
        .zip(types)
        .map(|(count, (name, _))| format!("{name}={count}"))
        .collect();

    let h = index.header();
    println!("{title}");
    println!("Index file:  {}", path.display());
    println!("Size:        {}", format_bytes(h.file_len));
    println!("Created:     {}", format_timestamp_local(h.created_at));
    println!(
        "Format:      v{} (rules_hash={:#018x})",
        h.version, h.rules_hash
    );
    println!("Roots:       {}", roots.join(", "));
    println!("Directories: {} (uncertain={uncertain})", dirs.len());
    println!("Entries:     {entries}");
    println!("Types:       {}", per_type.join(" "));
}

fn usage_measure(cli: &Cli) -> Measure {
    if cli.apparent_size {
        Measure::Size
    } else {
        Measure::Disk
    }
}

/// The directory to show, as it is written in the index, or `None` for the overview of file systems.
fn usage_start(dir: Option<&Path>, set: &IndexSet) -> Result<Option<Vec<u8>>, String> {
    let Some(dir) = dir else {
        return Ok(set.usage().start(set));
    };
    let shown = sanitize_for_terminal(dir.as_os_str().as_bytes());
    let full = dir.canonicalize().map_err(|e| format!("{shown}: {e}"))?;
    let path = full.as_os_str().as_bytes();
    match set.usage().view(set, Some(path), false, Measure::Disk, 0) {
        Some(_) => Ok(Some(path.to_vec())),
        None if !full.is_dir() => Err(format!("{shown} is not a directory.")),
        None => Err(format!(
            "{shown} is not in the index. It may be new, excluded, or outside the roots (see `flocate --stats`)."
        )),
    }
}

fn run_usage(dir: Option<&Path>, cli: &Cli, set: &IndexSet) -> ExitCode {
    let measure = usage_measure(cli);
    let pretty = stdout_is_tty() && !cli.plain;
    let limit = cli.limit.unwrap_or(if pretty { 25 } else { usize::MAX });
    let view = match usage_start(dir, set) {
        Ok(path) => set
            .usage()
            .view(set, path.as_deref(), false, measure, limit),
        Err(msg) => {
            eprintln!("flocate: {msg}");
            return ExitCode::from(2);
        }
    };
    let Some(view) = view else {
        return ExitCode::from(1);
    };
    match write_usage(io::stdout().lock(), &view, &set.updated_label(), pretty) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("flocate: output error: {e}");
            ExitCode::from(2)
        }
    }
}

fn run_search(query: &Query, cli: &Cli, set: &IndexSet) -> ExitCode {
    let ctx = SearchContext::current();
    let is_tty = stdout_is_tty();
    let limit = cli.limit.or(if is_tty && !cli.print0 && !cli.count {
        Some(25)
    } else {
        None
    });

    // Count what would have been written, so that hidden and removed files are left out in the same way.
    let mut out: Box<dyn Write> = if cli.count {
        Box::new(io::sink())
    } else {
        Box::new(io::stdout().lock())
    };
    let opts = OutputOptions {
        is_tty: is_tty && !cli.count,
        plain: cli.plain,
        print0: cli.print0,
        no_check: cli.no_check,
        limit,
        all_matches: cli.all_matches,
    };

    let res = if query.content_query.is_some() {
        let (hits, _) = set
            .search_content(query, &ctx, None, limit, DEFAULT_MAX_GREP_FILE_SIZE)
            .unwrap_or_default();
        write_content_hits(&mut out, set, &hits, query, opts)
    } else {
        let (hits, _) = set.search(query, &ctx, None, None).unwrap_or_default();
        write_hits(&mut out, set, &hits, query, opts)
    };

    if let (true, Ok(found)) = (cli.count, &res) {
        if let Err(e) = writeln!(io::stdout(), "{found}") {
            if e.kind() != io::ErrorKind::BrokenPipe {
                eprintln!("flocate: output error: {e}");
                return ExitCode::from(2);
            }
        }
    }
    match res {
        Ok(0) => ExitCode::from(1),
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("flocate: output error: {e}");
            ExitCode::from(2)
        }
    }
}
