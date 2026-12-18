---
name: flocate-release
description: >-
  Use when creating a new release of flocate, bumping its version, building RPM
  and SRPM packages via rpmbuild, or publishing downloadable RPM packages to
  GitHub Releases (alun-hub/flocate).
---

# flocate Release & RPM Publishing Workflow

This skill guides releasing a new version of `flocate`, verifying version
consistency, building binary `.rpm` and `.src.rpm` packages with `rpmbuild`,
generating `SHA256SUMS`, tagging Git, and uploading the RPM artifacts to GitHub
Releases via `gh`.

## Versioning Convention (Mandatory)

`flocate` uses **one segment after the dot** for release versions (`0.5`, `0.6`,
`0.7`, …) so GitHub Releases sort chronologically. Because Cargo requires
3-part SemVer, `Cargo.toml` appends `.0`.

All five locations **must** match before building:

| File | Field | Example for `0.6` |
|---|---|---|
| `packaging/flocate.spec` | `Version:` | `0.6` |
| `src/config.rs` | `pub const APP_VERSION` | `"0.6"` |
| `doc/flocate.1` | `.TH FLOCATE 1 ...` | `"flocate 0.6"` |
| `Cargo.toml` | `version =` | `"0.6.0"` |
| Git tag & GitHub Release | tag name | `v0.6` |

## Prerequisites

- `git`, `cargo`, `rpmbuild`, `groff`, `sha256sum`, and `gh` (`gh auth status` authenticated).
- Clean working tree with all release changes committed (`git archive` only packages `HEAD`).

## Procedure

### 1. Bump Version & Changelog (if releasing a new version)
1. Update the version in all four files listed above (`packaging/flocate.spec`, `src/config.rs`, `doc/flocate.1`, `Cargo.toml`).
2. Add a new `%changelog` entry at the top of `packaging/flocate.spec` (reset `Release:` to `1%{?dist}`).
3. Refresh `Cargo.lock` (`cargo test --offline`) and lint the manpage (`groff -man -Tutf8 -z -ww doc/flocate.1`).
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
- Verifies clean `git status` and version parity across all 4 files.
- Runs `cargo test --offline` and `groff` manpage checks.
- Builds `flocate-<VERSION>.tar.gz` from `HEAD` via `git archive`.
- Runs `rpmbuild -ba` in an isolated `_topdir` (`dist/rpmbuild/` or `/tmp/flocate-rpmbuild-*`) and copies the resulting `.rpm`, `.src.rpm`, and `SHA256SUMS` into `dist/release-<VERSION>/`.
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

Optional flags:
- `--rpm-only`: Run checks and build `.rpm`, `.src.rpm`, and `SHA256SUMS` into `dist/release-<VERSION>/` without tagging or uploading.
- `--publish`: Reuse already-built artifacts in `dist/release-<VERSION>/` (or build if missing), create/push annotated tag `v<VERSION>`, and publish/update the GitHub Release via `gh release create` with the `.rpm`, `.src.rpm`, and `SHA256SUMS` attached.
- `--notes-file <PATH>`: Use a custom release notes markdown file (defaults to `--generate-notes`).
- `--prerelease`: Mark the GitHub Release as a pre-release.

### 4. Verify Release
Confirm the release URL and downloadable assets:
```bash
gh release view "v<VERSION>"
```
