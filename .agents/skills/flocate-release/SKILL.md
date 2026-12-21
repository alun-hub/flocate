---
name: flocate-release
description: >-
  Use when creating a new release of flocate, bumping its version, building RPM
  and SRPM packages via rpmbuild, or publishing a release. Every release goes to
  both GitHub Releases and Fedora COPR (alun-hub/flocate).
---

# flocate Release & RPM Publishing Workflow

This skill guides releasing a new version of `flocate`, verifying version
consistency, building binary `.rpm` and `.src.rpm` packages with `rpmbuild`,
generating `SHA256SUMS`, tagging Git, uploading the RPM artifacts to GitHub
Releases via `gh`, and building the release in Fedora COPR.

**A release is not finished until it is in COPR.** Users who installed from COPR only get versions
that are built there. `release.sh` does it automatically; never skip it or report a release as done
before step 5 is verified.

## Versioning Convention (Mandatory)

`flocate` uses **one segment after the dot**, always with two digits from `0.51` on:

- **Minor release** (fixes, small features): add 1, e.g. `0.51` → `0.52` → `0.53`.
- **Major step** (large changes; ask the user if unsure): next multiple of ten, e.g. `0.53` → `0.60`.

Never write `0.6` for `0.60`: the part after the dot is compared as an integer by RPM, SemVer and
GitHub, so `0.6` sorts *before* `0.51` and `dnf` would treat it as a downgrade. `release.sh`
rejects versions that are not two-digit or not newer than the latest tag. Because Cargo requires
3-part SemVer, `Cargo.toml` appends `.0`.

All five locations **must** match before building:

| File | Field | Example for `0.51` |
|---|---|---|
| `packaging/flocate.spec` | `Version:` | `0.51` |
| `src/config.rs` | `pub const APP_VERSION` | `"0.51"` |
| `doc/flocate.1` | `.TH FLOCATE 1 ...` | `"flocate 0.51"` |
| `Cargo.toml` | `version =` | `"0.51.0"` |
| Git tag & GitHub Release | tag name | `v0.51` |

## Prerequisites

- `git`, `cargo`, `rpmbuild`, `groff`, `sha256sum`, and `gh` (`gh auth status` authenticated).
- `podman` and `copr-cli` with a valid token in `~/.config/copr` (never print or commit that file). Check with `packaging/copr-build.sh --check`.
- Clean working tree with all release changes committed (`git archive` only packages `HEAD`).

## Procedure

### 1. Bump Version & Changelog (if releasing a new version)
1. Run the bump helper to update all four files, set the manpage date, refresh `Cargo.lock`, and insert a `%changelog` template (with `Release:` reset to `1%{?dist}`):
   ```bash
   ./.agents/skills/flocate-release/scripts/release.sh --bump <VERSION>
   ```
2. Replace the `TODO` placeholder in the new `%changelog` entry at the top of `packaging/flocate.spec`.
3. Run `./scripts/check.sh --offline` (also run automatically by `release.sh`).
4. Commit the version bump:
   ```bash
   git add Cargo.toml Cargo.lock src/config.rs doc/flocate.1 packaging/flocate.spec
   git commit -m "Release <VERSION>"
   ```

### 2. Build & Verify RPM Packages Locally
Run the bundled helper script [scripts/release.sh](./scripts/release.sh) in
`--rpm-only` mode first to verify tests, version sync, tarball creation, and
`rpmbuild -ba` without touching GitHub:

```bash
./.agents/skills/flocate-release/scripts/release.sh --rpm-only
```

The script automatically:
- Verifies clean `git status`, version parity across all 4 files plus `Cargo.lock`, and that the top `%changelog` entry matches `<VERSION>-1`.
- Runs `./scripts/check.sh --offline` (line limit `< 1000`, `cargo check`, `clippy`, tests, Web UI JS syntax, completions drift, `third-party-licenses.py --check-spec`, `groff`, `shellcheck`, `rpmlint`).
- Creates the source tarball and the vendored crates from `HEAD` via `packaging/make-sources.sh`.
- Runs `rpmbuild -ba` in an isolated `_topdir` (`~/.cache/flocate-build/rpmbuild-*`), copies the resulting `.rpm`, `.src.rpm`, and `SHA256SUMS` into `dist/release-<VERSION>/`, and records `HEAD` in `dist/release-<VERSION>/COMMIT`.
- Prints `rpm -qip` and `rpm -qlp` so you can verify packaged files and metadata.

> **Sandbox note:** `rpmbuild` and `cargo test --offline` run offline, while
> `git push` and `gh release create` require network access (run those outside
> the network sandbox if needed).

### 3. Tag, Push & Publish GitHub Release
Once the RPM build and inspection succeed, run the publish step (or run the full
script without `--rpm-only`):

```bash
./.agents/skills/flocate-release/scripts/release.sh --publish
```

This also builds the release in COPR and waits for the result, which takes about 10 minutes in total.
Run it in the background if commands have a time limit, and check its exit code: a non-zero exit after
"Release published" means that the version is on GitHub but **not** in COPR.

Optional flags:
- `--rpm-only`: Run checks and build `.rpm`, `.src.rpm`, and `SHA256SUMS` into `dist/release-<VERSION>/` without tagging or uploading.
- `--publish`: Reuse already-built artifacts in `dist/release-<VERSION>/` (or build if missing), create/push annotated tag `v<VERSION>`, and publish/update the GitHub Release via `gh release create` with the `.rpm`, `.src.rpm`, and `SHA256SUMS` attached.
- `--notes-file <PATH>`: Use a custom release notes markdown file (defaults to `--generate-notes`).
- `--prerelease`: Mark the GitHub Release as a pre-release. The only case where COPR is skipped.
- `--clean-dist`: Remove old `dist/release-*` directories, keeping only the 2 most recent.
- `--publish` verifies `dist/release-<VERSION>/COMMIT` matches `HEAD` and rebuilds if stale or missing. If the GitHub Release already exists (e.g. from CI), it uploads with `--clobber` and updates title/notes/prerelease metadata via `gh release edit`.

### 4. Verify Release
Confirm the release URL and downloadable assets:
```bash
gh release view "v<VERSION>"
```

### 5. Verify COPR (Mandatory)
Check that the version was built, and that it can be installed:

```bash
copr-cli get-package alun-hub/flocate --name flocate --with-latest-succeeded-build
podman run --rm registry.fedoraproject.org/fedora:45 sh -c \
  'dnf -y -q install dnf5-plugins && dnf -y copr enable alun-hub/flocate && dnf -y install flocate && flocate --version'
```

If the COPR step failed, fix the cause and run only that step again:

```bash
packaging/copr-build.sh --dry-run    # source RPM + offline test builds on Fedora 44 and 45, no upload
packaging/copr-build.sh              # the same, then upload and wait
```

- Both commands use the latest tag; choose another with `--tag v<VERSION>`.
- If waiting is interrupted, the build continues on the server: `copr-cli watch-build <ID>`. Do not
  upload it again.
- A version that COPR already has is not uploaded again. To rebuild it, use `--release 2` (3, …):
  COPR users only get an update if the package release increases.
- **COPR is public** and gets the complete source code. The script refuses to upload while the GitHub
  repository is private.
- When a new Fedora version is out, add it to `FLOCATE_COPR_CHROOTS` in the script, to the project
  (`copr-cli modify flocate --chroot …`, listing all chroots) and to the README.
