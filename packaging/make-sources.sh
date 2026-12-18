#!/usr/bin/env bash
# Create the source files of packaging/flocate.spec for a git ref:
#
#   packaging/make-sources.sh REF OUTDIR
#
#   flocate-VERSION.tar.gz          the repository at REF (git archive)
#   flocate-VERSION-vendor.tar.xz   all crates from Cargo.lock, their licenses and a Cargo config that
#                                   uses them, so that the package builds without network access
#   flocate.spec                    the spec at REF
#
# Needs network access unless all crates are already in the local Cargo cache. Cargo verifies every
# crate against the checksums in Cargo.lock.
set -euo pipefail

REF="${1:?usage: make-sources.sh REF OUTDIR}"
OUTDIR="${2:?usage: make-sources.sh REF OUTDIR}"
REPO_ROOT="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
mkdir -p "$OUTDIR"
OUTDIR="$(cd "$OUTDIR" && pwd)"

git -C "$REPO_ROOT" show "${REF}:packaging/flocate.spec" > "$OUTDIR/flocate.spec"
VERSION="$(awk '/^Version:/ {print $2; exit}' "$OUTDIR/flocate.spec")"
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+$ ]] || { echo "ERROR: bad Version '$VERSION' in spec at $REF" >&2; exit 2; }

git -C "$REPO_ROOT" archive --format=tar.gz --prefix="flocate-${VERSION}/" "${REF}^{commit}" \
  -o "$OUTDIR/flocate-${VERSION}.tar.gz"

# Not below /tmp: cargo reads configuration from all parent directories, and other users could create
# one there.
BUILD_BASE="${XDG_CACHE_HOME:-$HOME/.cache}/flocate-build"
mkdir -p "$BUILD_BASE"
WORK="$(mktemp -d "$BUILD_BASE/XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
tar -xzf "$OUTDIR/flocate-${VERSION}.tar.gz" -C "$WORK"
cd "$WORK/flocate-${VERSION}"
packaging/third-party-licenses.py > "$WORK/THIRD-PARTY-LICENSES"
cargo vendor --locked vendor > "$WORK/config.toml" 2> "$WORK/vendor.log" || { cat "$WORK/vendor.log" >&2; exit 1; }
mkdir -p .cargo
mv "$WORK/config.toml" .cargo/config.toml
mv "$WORK/THIRD-PARTY-LICENSES" .
# Reproducible: fixed order, owner and time (that of the commit).
MTIME="$(git -C "$REPO_ROOT" log -1 --format=%cI "${REF}^{commit}")"
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="$MTIME" \
  -cf - .cargo vendor THIRD-PARTY-LICENSES | xz -T1 -6 > "$OUTDIR/flocate-${VERSION}-vendor.tar.xz"
