# Sources are created by packaging/make-sources.sh. Source1 contains all crates, since build systems
# such as COPR have no network access.

# Rust inner attributes (`#![...]`) in the debugsource package look like invalid shebangs.
%global __brp_mangle_shebangs_exclude_from ^/usr/src/debug/

Name:           flocate
Version:        0.69
Release:        1%{?dist}
Summary:        Fast fuzzy filesystem locator with TUI, Web UI, and disk usage

# flocate itself is MIT; the rest are the licenses of the statically linked crates
# and, for OFL-1.1, the fonts of the Web UI (see THIRD-PARTY-LICENSES).
License:        MIT AND (MIT OR Apache-2.0) AND (Apache-2.0 OR BSL-1.0) AND (Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT) AND OFL-1.1 AND Unicode-3.0 AND (Unlicense OR MIT) AND Zlib AND (Zlib OR Apache-2.0 OR MIT)
URL:            https://github.com/alun-hub/flocate
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.xz

BuildRequires:  cargo
BuildRequires:  rustc
BuildRequires:  gcc
BuildRequires:  systemd-rpm-macros

%description
flocate is a standalone, zero-copy memory-mapped fuzzy file locator for Linux
written in Rust. It combines the speed of locate with subword
Damerau-Levenshtein typo tolerance, mixed-case and space matching, file type
classification (bin, conf, lib, dir, script, code, doc, etc.), time and size
filters, wildcards, index-guided parallel content grep, instant disk usage
analysis (--du), an interactive TUI, and a loopback-only local Web UI.

Install the optional flocate-kde package to search from KRunner in KDE Plasma.

%package kde
Summary:        Search files with flocate from KRunner in KDE Plasma
BuildArch:      noarch
Requires:       %{name} = %{version}-%{release}
Requires:       kf6-filesystem
Recommends:     konsole
Recommends:     dolphin

%description kde
Finds files from KRunner and the application launcher of KDE Plasma, also when
their names are misspelled.

%prep
%autosetup -n %{name}-%{version} -a 1

%build
cargo build --release --locked --offline

%check
cargo test --release --locked --offline

%install
install -Dpm 0755 target/release/flocate %{buildroot}%{_bindir}/flocate

# Man page
install -Dpm 0644 doc/flocate.1 %{buildroot}%{_mandir}/man1/flocate.1

# Shell completions
install -Dpm 0644 contrib/completions/flocate.bash %{buildroot}%{_datadir}/bash-completion/completions/flocate
install -Dpm 0644 contrib/completions/_flocate %{buildroot}%{_datadir}/zsh/site-functions/_flocate
install -Dpm 0644 contrib/completions/flocate.fish %{buildroot}%{_datadir}/fish/vendor_completions.d/flocate.fish

# Shell integration helpers
install -Dpm 0644 contrib/shell/flocate.bash %{buildroot}%{_datadir}/flocate/shell/flocate.bash
install -Dpm 0644 contrib/shell/flocate.zsh %{buildroot}%{_datadir}/flocate/shell/flocate.zsh
install -Dpm 0644 contrib/shell/flocate.fish %{buildroot}%{_datadir}/flocate/shell/flocate.fish

# System group and cache directory for the shared index (`flocate --system`)
install -Dpm 0644 contrib/sysusers.d/flocate.conf %{buildroot}%{_sysusersdir}/flocate.conf
install -d %{buildroot}%{_localstatedir}/cache/flocate
touch %{buildroot}%{_localstatedir}/cache/flocate/index.floc
touch %{buildroot}%{_localstatedir}/cache/flocate/index.floc.lock

# Systemd units (system updater + user updater/web UI)
install -Dpm 0644 contrib/systemd/flocate-update.service %{buildroot}%{_unitdir}/flocate-update.service
install -Dpm 0644 contrib/systemd/flocate-update.timer %{buildroot}%{_unitdir}/flocate-update.timer
install -Dpm 0644 contrib/systemd/user/flocate-update.service %{buildroot}%{_userunitdir}/flocate-update.service
install -Dpm 0644 contrib/systemd/user/flocate-update.timer %{buildroot}%{_userunitdir}/flocate-update.timer
install -Dpm 0644 contrib/systemd/user/flocate-web.service %{buildroot}%{_userunitdir}/flocate-web.service
sed -i 's|%h/.local/bin/flocate|%{_bindir}/flocate|g' \
    %{buildroot}%{_userunitdir}/flocate-update.service \
    %{buildroot}%{_userunitdir}/flocate-web.service

# KRunner plugin
install -Dpm 0644 contrib/kde/io.github.alun_hub.flocate.desktop %{buildroot}%{_datadir}/krunner/dbusplugins/io.github.alun_hub.flocate.desktop
install -Dpm 0644 contrib/kde/io.github.alun_hub.flocate.service %{buildroot}%{_datadir}/dbus-1/services/io.github.alun_hub.flocate.service

%post
%systemd_post flocate-update.timer
%systemd_user_post flocate-update.timer flocate-web.service

%preun
%systemd_preun flocate-update.timer
%systemd_user_preun flocate-update.timer flocate-web.service

%postun
%systemd_postun_with_restart flocate-update.timer
%systemd_user_postun_with_restart flocate-update.timer flocate-web.service

%files
%license LICENSE THIRD-PARTY-LICENSES
%doc README.md contrib/flocate.example.toml doc/SHARED_INDEX.md
# setgid (never setuid): the group is only used for opening the shared system index
%attr(2755,root,flocate) %{_bindir}/flocate
%{_sysusersdir}/flocate.conf
%dir %attr(0750,root,flocate) %{_localstatedir}/cache/flocate
%ghost %attr(0640,root,flocate) %{_localstatedir}/cache/flocate/index.floc
%ghost %attr(0600,root,root) %{_localstatedir}/cache/flocate/index.floc.lock
%{_mandir}/man1/flocate.1*
%{_datadir}/bash-completion/completions/flocate
%{_datadir}/zsh/site-functions/_flocate
%{_datadir}/fish/vendor_completions.d/flocate.fish
%{_datadir}/flocate/shell/flocate.bash
%{_datadir}/flocate/shell/flocate.zsh
%{_datadir}/flocate/shell/flocate.fish
%{_unitdir}/flocate-update.service
%{_unitdir}/flocate-update.timer
%{_userunitdir}/flocate-update.service
%{_userunitdir}/flocate-update.timer
%{_userunitdir}/flocate-web.service

%files kde
%license LICENSE
%dir %{_datadir}/krunner
%dir %{_datadir}/krunner/dbusplugins
%{_datadir}/krunner/dbusplugins/io.github.alun_hub.flocate.desktop
%{_datadir}/dbus-1/services/io.github.alun_hub.flocate.service

%changelog
* Mon Dec 21 2026 alun <alun@localhost> - 0.69-1
- Release 0.69: Search from KRunner and the application launcher of KDE Plasma, with
  the new package flocate-kde
- Rank misspelled words higher, above all words with two swapped letters, and names
  where the letters are only scattered last
- Open folders from the overview of disk usage in the Web UI

* Sun Dec 20 2026 alun <alun@localhost> - 0.68-1
- Release 0.68: Show which file systems, folders and files take up the most space
- Add --du and --apparent-size, and Alt+D in the TUI and the Web UI
- Store the space that files take on the disk in the index. The new format requires
  one "flocate --update" for each index, which the timers do by themselves

* Sat Dec 19 2026 alun <alun@localhost> - 0.67-1
- Release 0.67: Wildcards such as *.conf, also in exclusions
- Open the folder of the selected file in the file manager
- Add --all-matches and --count
- Shorten long paths in the middle in the TUI, so that the file name is visible
- Highlight the found text in the results of a content search

* Sat Dec 19 2026 alun <alun@localhost> - 0.66-1
- Release 0.66: Filter by time of change and size, and sort by them
- Keep the search in the address of the Web UI, so that Back and bookmarks work
- Notice updated indexes in a TUI or Web UI that is left open
- Show both indexes in --stats
- Never open another file than the selected one after an index update in the Web UI

* Sat Dec 19 2026 alun <alun@localhost> - 0.65-1
- Release 0.65: Copy the selected path and update the index from the TUI
- Light and dark mode in the Web UI
- Show tabs in lines found by a content search as spaces

* Sat Dec 19 2026 alun <alun@localhost> - 0.64-1
- Release 0.64: New design of the Web UI, with its fonts included
- Step through all matches in a file in the Web UI, and show whole files

* Sat Dec 19 2026 alun <alun@localhost> - 0.63-1
- Release 0.63: Rank files in /etc and the command directories higher
- Rank container storage, build chroots, package stores and translations lower

* Sat Dec 19 2026 alun <alun@localhost> - 0.62-1
- Release 0.62: Scroll the TUI preview and step through all matches in a file
- Explain why the Web UI refuses to run as root

* Fri Dec 18 2026 alun <alun@localhost> - 0.61-1
- Release 0.61: Count only visible entries in the number of indexed files
- Build offline from vendored crates, run the tests and ship third-party licenses

* Fri Dec 18 2026 alun <alun@localhost> - 0.60-1
- Release 0.60: Search the personal and the shared system index together by default
- Add --user to search only the personal index
- Show which indexes are searched and when they were updated in the TUI and Web UI

* Fri Dec 18 2026 alun <alun@localhost> - 0.51-1
- Release 0.51: Create the flocate group and install the binary setgid flocate, so all users can
  search a root-built index with --system (only entries in directories they can list)
- Keep the shared system index readable after updates
- Do not count or rank entries hidden from the user in --system searches
- Offer to build the index on first start, document systemd timers, and ship the MIT license

* Fri Dec 18 2026 alun <alun@localhost> - 0.5-1
- Release 0.5: Local Web UI on 127.0.0.1, [web] config, and flocate-web.service systemd units

* Fri Dec 18 2026 alun <alun@localhost> - 0.4-1
- Release 0.4: RPM packaging, manpage, shell completions, and shared system index support
