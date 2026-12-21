complete -c flocate -l root -d 'Custom root directories for a standalone index (requires --db)' -r -F
complete -c flocate -l config -d 'Path to config file (default: ~/.config/flocate/config.toml or /etc/flocate/config.toml)' -r -F
complete -c flocate -l completions -d 'Generate shell completion script (bash, zsh, fish) and print to stdout' -r -f -a "bash\t''
elvish\t''
fish\t''
powershell\t''
zsh\t''"
complete -c flocate -l db -d 'Path to index file' -r -F
complete -c flocate -l threads -d 'Number of parallel threads during indexing' -r
complete -c flocate -l du -d 'Show what takes up the most space in a directory, or in everything that is indexed (with -i: in the TUI)' -r -F
complete -c flocate -s t -l type -d 'Filter by file type (e.g. conf, bin, lib, dir — comma-separated)' -r
complete -c flocate -s d -l dir -d 'Restrict search to a directory (absolute prefix or substring)' -r
complete -c flocate -s m -l mode -d 'Match mode: exact (whole name), substring, fuzzy (letters in order, with gaps) or broad (also misspelled; default)' -r
complete -c flocate -l changed -d 'Only files changed in a period, e.g. 7d (the last 7 days), today, 2026-12-01 or 2026-12-01..2026-12-24' -r
complete -c flocate -l size -d 'Only files of a size, e.g. 100M (at least), ..10K (at most) or 1M..1G' -r
complete -c flocate -l sort -d 'Order of the results: best (best match; default), changed (last changed first) or size (largest first)' -r
complete -c flocate -s g -l grep -d 'Search text inside matching files (skips binaries, media, archives, and >2 MiB files)' -r
complete -c flocate -l exclude -d 'Exclude paths or filenames containing this pattern' -r
complete -c flocate -s n -l limit -d 'Maximum number of files to show (default 25 in TTY, unlimited when piped)' -r
complete -c flocate -l bind -d 'Override bind address for --web (default: 127.0.0.1)' -r
complete -c flocate -l port -d 'Override listen port for --web (default: 7878)' -r
complete -c flocate -l update -d 'Update the search index'
complete -c flocate -l full -d 'Force a full reindex (used with --update)'
complete -c flocate -l system -d 'Search only the shared root-built system index (/var/cache/flocate/index.floc)'
complete -c flocate -l user -d 'Search only your own index, not the shared system index'
complete -c flocate -l stats -d 'Show index statistics'
complete -c flocate -l apparent-size -d 'With --du, go by the sizes of the files instead of the space they take on the disk'
complete -c flocate -l all-matches -d 'With --grep, show every matching line instead of the first one in each file (path:line:text when piped)'
complete -c flocate -s c -l count -d 'Print only the number of files found'
complete -c flocate -s 0 -l print0 -d 'NUL-separated raw output for scripts (xargs -0)'
complete -c flocate -l plain -d 'Print plain paths without colors or badges'
complete -c flocate -l no-check -d 'Skip lstat existence checks before displaying results'
complete -c flocate -s i -l interactive -d 'Launch interactive TUI (draws on /dev/tty, writes selected path to stdout)'
complete -c flocate -l web -d 'Start the local Web UI server on 127.0.0.1 (configurable via [web] in config.toml)'
complete -c flocate -l web-if-enabled -d 'Start the Web UI only if `[web] enabled = true` in config.toml (for systemd services)'
complete -c flocate -l open -d 'Open the Web UI in the default browser when starting --web'
complete -c flocate -l krunner -d 'Answer searches from KRunner and the KDE application launcher (started by D-Bus when needed)'
complete -c flocate -s h -l help -d 'Print help'
complete -c flocate -s V -l version -d 'Print version'
