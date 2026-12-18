use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};

use flocate::classify::TypeFlags;
use flocate::config::{APP_VERSION, RuntimeConfig};
use flocate::index::format::{DIR_FLAG_UNCERTAIN, IndexError, IndexFile};
use flocate::index::walker::{UpdateReason, update_index};
use flocate::output::{
    OutputOptions, format_bytes, format_timestamp_local, sanitize_for_terminal,
    stdin_and_stdout_are_tty, stdout_is_tty, write_content_hits, write_hits,
};
use flocate::search::content::{DEFAULT_MAX_GREP_FILE_SIZE, search_content_cancellable};
use flocate::search::matcher::MatchMode;
use flocate::search::query::Query;
use flocate::search::ranker::{SearchContext, search_index};
use flocate::security::{
    drop_privileges_permanently, is_running_as_root, open_system_index_and_drop,
};
use flocate::tui::{TuiOptions, run_tui, write_selected_path};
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

    /// Search the shared root-built system index (/var/cache/flocate/index.floc) with visibility filtering
    #[arg(long)]
    system: bool,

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

    /// Filter by file type (e.g. conf, bin, lib, dir — comma-separated)
    #[arg(short = 't', long = "type", value_name = "TYPES")]
    types: Vec<String>,

    /// Restrict search to a directory (absolute prefix or substring)
    #[arg(short = 'd', long = "dir", value_name = "DIR")]
    dir: Option<String>,

    /// Match level: exact, substring, fuzzy, or typo/broad (default: broad)
    #[arg(short = 'm', long = "mode", value_name = "MODE")]
    mode: Option<String>,

    /// Search text inside matching files (skips binaries, media, archives, and >2 MiB files)
    #[arg(short = 'g', long = "grep", value_name = "TEXT")]
    grep: Option<String>,

    /// Exclude paths or filenames containing this pattern
    #[arg(long = "exclude", value_name = "PATTERN")]
    excludes: Vec<String>,

    /// Maximum number of hits to show (default 25 in TTY, unlimited when piped)
    #[arg(short = 'n', long = "limit", value_name = "N")]
    limit: Option<usize>,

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

    // Security boundary: if searching the shared system index (`--system`), open ONLY the
    // hardcoded system index path and permanently drop any elevated GID immediately.
    // For all other operations, drop privileges immediately before touching any files.
    let preopened_system_index: Option<IndexFile> =
        if cli.system && !cli.update && !cli.stats {
            if cli.db.is_some() {
                let _ = drop_privileges_permanently();
                eprintln!("flocate: --system cannot be combined with --db.");
                return ExitCode::from(2);
            }
            match open_system_index_and_drop() {
                Ok(idx) => Some(idx),
                Err(e) => {
                    eprintln!("flocate: {e}");
                    return ExitCode::from(2);
                }
            }
        } else {
            if let Err(msg) = drop_privileges_permanently() {
                eprintln!("flocate: {msg}");
                return ExitCode::from(2);
            }
            if cli.system && cli.stats && !is_running_as_root() {
                eprintln!("flocate: --stats with --system requires root privileges.");
                return ExitCode::from(2);
            }
            if cli.system && cli.update && !is_running_as_root() {
                eprintln!("flocate: --update with --system requires root privileges.");
                return ExitCode::from(2);
            }
            None
        };

    // Enforce PLAN.md rule: `--root` requires `--db` so the default index is never overwritten by mistake.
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
        return run_stats(&cfg);
    }

    if cli.web || cli.web_if_enabled {
        if cli.web_if_enabled && !cli.web && !cfg.web.enabled {
            eprintln!("flocate: Web UI is disabled in config.toml ([web] enabled = false). Exiting.");
            return ExitCode::SUCCESS;
        }
        let enforce_visibility = cli.system && !is_running_as_root();
        let web_opts = WebServerOptions {
            bind: cli.bind.unwrap_or_else(|| cfg.web.bind.clone()),
            port: cli.port.unwrap_or(cfg.web.port),
            open_browser: cli.open || cfg.web.open_browser,
            no_check: cli.no_check,
            enforce_visibility,
            is_system: cli.system,
        };
        return match run_web_server(cfg, web_opts, preopened_system_index) {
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

    let mut query = match Query::from_cli(&cli.query, &cli.types, &cli.excludes, cli.dir.as_deref()) {
        Ok(q) => q,
        Err(msg) => {
            eprintln!("flocate: {msg}");
            return ExitCode::from(2);
        }
    };
    query.match_mode = match_mode;
    if let Some(ref g) = cli.grep {
        let trimmed = g.trim();
        if !trimmed.is_empty() {
            query.content_query = Some(trimmed.to_string());
        }
    }

    let enforce_visibility = cli.system && !is_running_as_root();

    if cli.interactive || (query.is_empty() && stdin_and_stdout_are_tty()) {
        return run_interactive(&cfg, &cli, &query, preopened_system_index, enforce_visibility);
    }

    if query.is_empty() {
        let mut cmd = Cli::command();
        let _ = cmd.print_help();
        eprintln!();
        return ExitCode::from(2);
    }

    run_search(&cfg, &query, &cli, preopened_system_index, enforce_visibility)
}

fn run_interactive(
    cfg: &RuntimeConfig,
    cli: &Cli,
    base_query: &Query,
    preopened: Option<IndexFile>,
    enforce_visibility: bool,
) -> ExitCode {
    let index = match preopened {
        Some(i) => Arc::new(i),
        None => match IndexFile::open(&cfg.db_path) {
            Ok(i) => Arc::new(i),
            Err(IndexError::NotFound(_)) => match prompt_initial_index_on_tty(cfg) {
                Ok(true) => {
                    if run_update(cfg, false) != ExitCode::SUCCESS {
                        return ExitCode::from(2);
                    }
                    match IndexFile::open(&cfg.db_path) {
                        Ok(i) => Arc::new(i),
                        Err(e) => {
                            eprintln!("flocate: {e}");
                            return ExitCode::from(2);
                        }
                    }
                }
                Ok(false) => {
                    eprintln!("flocate: skipped initial indexing. Run `flocate --update` when ready.");
                    return ExitCode::from(1);
                }
                Err(()) => {
                    eprintln!(
                        "flocate: No index found at {}. Run `flocate --update` first.",
                        cfg.db_path.display()
                    );
                    return ExitCode::from(2);
                }
            },
            Err(e) => {
                eprintln!("flocate: {e}");
                return ExitCode::from(2);
            }
        },
    };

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

    let opts = TuiOptions {
        initial_input,
        initial_mode: base_query.match_mode,
        base_types: cli_only.type_filter,
        base_excludes: cli_only.excludes,
        base_dir: cli_only.dir_filter,
        no_check: cli.no_check,
        enforce_visibility,
        editor: cfg.editor.clone(),
    };

    match run_tui(index, opts) {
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
    let mut tty_out = OpenOptions::new().write(true).open("/dev/tty").map_err(|_| ())?;
    let tty_in = OpenOptions::new().read(true).open("/dev/tty").map_err(|_| ())?;

    let roots_display: Vec<String> = cfg
        .roots
        .iter()
        .map(|r| r.display().to_string())
        .collect();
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
                UpdateReason::RulesChanged => {
                    "full (rules/roots changed)".to_string()
                }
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

fn run_stats(cfg: &RuntimeConfig) -> ExitCode {
    let index = match IndexFile::open(&cfg.db_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("flocate: {e}");
            return ExitCode::from(2);
        }
    };

    let h = index.header();
    let mut dirs = 0u64;
    let mut bins = 0u64;
    let mut confs = 0u64;
    let mut libs = 0u64;
    let mut scripts = 0u64;
    let mut docs = 0u64;
    let mut code = 0u64;
    let mut links = 0u64;

    for e in index.entries() {
        let tf = TypeFlags(e.type_flags);
        if tf.contains(TypeFlags::DIR) {
            dirs += 1;
        }
        if tf.contains(TypeFlags::BIN) {
            bins += 1;
        }
        if tf.contains(TypeFlags::CONF) {
            confs += 1;
        }
        if tf.contains(TypeFlags::LIB) {
            libs += 1;
        }
        if tf.contains(TypeFlags::SCRIPT) {
            scripts += 1;
        }
        if tf.contains(TypeFlags::DOC) {
            docs += 1;
        }
        if tf.contains(TypeFlags::CODE) {
            code += 1;
        }
        if tf.contains(TypeFlags::LINK) {
            links += 1;
        }
    }

    let roots_str: Vec<String> = index
        .roots()
        .into_iter()
        .map(sanitize_for_terminal)
        .collect();

    let uncertain_dirs = index
        .dirs()
        .iter()
        .filter(|d| (d.flags & DIR_FLAG_UNCERTAIN) != 0)
        .count();

    println!("Index file:  {}", cfg.db_path.display());
    if let Some(ref cp) = cfg.config_path {
        println!("Config:      {}", cp.display());
    }
    println!("Size:        {}", format_bytes(h.file_len));
    println!("Created:     {}", format_timestamp_local(h.created_at));
    println!("Format:      v{} (rules_hash={:#018x})", h.version, h.rules_hash);
    println!("Roots:       {}", roots_str.join(", "));
    println!("Directories: {} (uncertain={uncertain_dirs})", h.dir_count);
    println!("Entries:     {}", h.entry_count);
    println!(
        "Types:       dir={dirs} bin={bins} conf={confs} lib={libs} script={scripts} code={code} doc={docs} link={links}"
    );

    ExitCode::SUCCESS
}

fn run_search(
    cfg: &RuntimeConfig,
    query: &Query,
    cli: &Cli,
    preopened: Option<IndexFile>,
    enforce_visibility: bool,
) -> ExitCode {
    let index = match preopened {
        Some(i) => i,
        None => match IndexFile::open(&cfg.db_path) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("flocate: {e}");
                return ExitCode::from(2);
            }
        },
    };

    let ctx = SearchContext::current();
    let is_tty = stdout_is_tty();
    let limit = cli.limit.or(if is_tty && !cli.print0 {
        Some(25)
    } else {
        None
    });

    let opts = OutputOptions {
        is_tty,
        plain: cli.plain,
        print0: cli.print0,
        no_check: cli.no_check,
        enforce_visibility,
        limit,
    };

    let stdout = io::stdout();
    let res = if query.content_query.is_some() {
        let (hits, _) = search_content_cancellable(
            &index,
            query,
            &ctx,
            None,
            limit,
            DEFAULT_MAX_GREP_FILE_SIZE,
            enforce_visibility,
        )
        .unwrap_or_default();
        write_content_hits(stdout.lock(), &index, &hits, query, opts)
    } else {
        let (hits, _stats) = search_index(&index, query, &ctx);
        write_hits(stdout.lock(), &index, &hits, query, opts)
    };

    match res {
        Ok(0) => ExitCode::from(1),
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("flocate: output error: {e}");
            ExitCode::from(2)
        }
    }
}
