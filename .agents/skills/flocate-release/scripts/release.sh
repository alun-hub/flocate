#!/usr/bin/env bash
set -euo pipefail

# flocate release helper: validates versions, runs tests, builds RPM + SRPM,
# generates SHA256SUMS, tags HEAD, pushes, publishes a GitHub Release, and builds it in Fedora COPR.

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

MODE="full"
NOTES_FILE=""
PRERELEASE=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --rpm-only)
      MODE="rpm-only"
      shift
      ;;
    --publish)
      MODE="publish"
      shift
      ;;
    --notes-file)
      NOTES_FILE="${2:-}"
      shift 2
      ;;
    --prerelease)
      PRERELEASE=1
      shift
      ;;
    -h|--help)
      cat <<'EOF'
Usage: release.sh [--rpm-only | --publish] [--notes-file FILE] [--prerelease]

Modes:
  (default)   Run checks, build RPM/SRPM, tag, push, publish GitHub Release, and build in COPR.
  --rpm-only  Run checks and build RPM/SRPM + SHA256SUMS into dist/release-<VERSION>/.
  --publish   Tag, push, and upload artifacts from dist/release-<VERSION>/ to GitHub Releases, then build in COPR.

A release always goes to COPR, except with --prerelease, since COPR users get it with `dnf upgrade`.
EOF
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

SPEC_FILE="packaging/flocate.spec"
VERSION="$(awk '/^Version:/ {print $2; exit}' "$SPEC_FILE")"

# 0.5 predates the two-digit scheme and may still be republished.
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]{2}$ && "$VERSION" != "0.5" ]]; then
  echo "ERROR: Spec Version '$VERSION' must have exactly two digits after the dot (e.g. 0.51, 0.60)." >&2
  exit 2
fi

# The minor part is compared as an integer by RPM, SemVer and GitHub, so 0.6 is older than 0.51.
# An existing tag for this version is fine: --publish may be rerun.
LATEST_TAG="$(git tag -l 'v[0-9]*' | sort -V | tail -n1)"
if [[ -n "$LATEST_TAG" && "$(printf '%s\n' "$LATEST_TAG" "v$VERSION" | sort -V | tail -n1)" != "v$VERSION" ]]; then
  echo "ERROR: Version $VERSION is older than the latest tag $LATEST_TAG." >&2
  exit 2
fi

TAG="v${VERSION}"
CARGO_VERSION="$(awk -F'"' '/^version[[:space:]]*=/ {print $2; exit}' Cargo.toml)"
APP_VERSION="$(awk -F'"' '/pub const APP_VERSION/ {print $2; exit}' src/config.rs)"
MAN_VERSION="$(awk -F'"' '/^\.TH FLOCATE / {print $4; exit}' doc/flocate.1)"

if [[ "$CARGO_VERSION" != "${VERSION}.0" ]]; then
  echo "ERROR: Version mismatch: Cargo.toml has '$CARGO_VERSION', expected '${VERSION}.0'." >&2
  exit 2
fi
if [[ "$APP_VERSION" != "$VERSION" ]]; then
  echo "ERROR: Version mismatch: src/config.rs APP_VERSION is '$APP_VERSION', expected '$VERSION'." >&2
  exit 2
fi
if [[ "$MAN_VERSION" != "flocate ${VERSION}" ]]; then
  echo "ERROR: Version mismatch: doc/flocate.1 header has '$MAN_VERSION', expected 'flocate ${VERSION}'." >&2
  exit 2
fi

OUT_DIR="$REPO_ROOT/dist/release-${VERSION}"

build_rpms() {
  if [[ -n "$(git status --porcelain)" ]]; then
    echo "ERROR: Working tree has uncommitted changes. Commit everything before building an RPM." >&2
    git status -s >&2
    exit 2
  fi

  echo "==> Running test suite and manpage lint..."
  cargo test --offline
  if command -v groff >/dev/null 2>&1; then
    groff -man -Tutf8 -z -ww doc/flocate.1
  fi

  local TOPDIR
  # Not below /tmp: cargo reads configuration from all parent directories, and other users could create
  # one there.
  local BUILD_BASE="${XDG_CACHE_HOME:-$HOME/.cache}/flocate-build"
  mkdir -p "$BUILD_BASE"
  TOPDIR="$(mktemp -d "$BUILD_BASE/rpmbuild-XXXXXX")"
  trap 'rm -rf "$TOPDIR"' RETURN

  mkdir -p "$TOPDIR"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS,TMP}

  echo "==> Creating source and vendor tarballs from HEAD..."
  packaging/make-sources.sh HEAD "$TOPDIR/SOURCES"
  cp "$TOPDIR/SOURCES/flocate.spec" "$TOPDIR/SPECS/flocate.spec"

  echo "==> Building RPM & SRPM via rpmbuild..."
  rpmbuild -ba \
    --define "_topdir $TOPDIR" \
    --define "_tmppath $TOPDIR/TMP" \
    "$TOPDIR/SPECS/flocate.spec"

  rm -rf "$OUT_DIR"
  mkdir -p "$OUT_DIR"

  # Copy main binary RPM (exclude debuginfo/debugsource if generated) and SRPM
  mapfile -t BIN_RPMS < <(find "$TOPDIR/RPMS" -type f -name "flocate-${VERSION}-*.rpm" ! -name "*debuginfo*" ! -name "*debugsource*" | sort)
  mapfile -t SRC_RPMS < <(find "$TOPDIR/SRPMS" -type f -name "flocate-${VERSION}-*.src.rpm" | sort)

  if [[ ${#BIN_RPMS[@]} -eq 0 ]]; then
    echo "ERROR: No binary RPM found in $TOPDIR/RPMS" >&2
    exit 1
  fi

  cp "${BIN_RPMS[@]}" "$OUT_DIR/"
  if [[ ${#SRC_RPMS[@]} -gt 0 ]]; then
    cp "${SRC_RPMS[@]}" "$OUT_DIR/"
  fi

  (
    cd "$OUT_DIR"
    sha256sum *.rpm > SHA256SUMS
  )

  echo "==> Built release artifacts in $OUT_DIR:"
  ls -lh "$OUT_DIR"
  echo "==> Inspecting primary RPM metadata & file list:"
  rpm -qip "$OUT_DIR/$(basename "${BIN_RPMS[0]}")"
  rpm -qlp "$OUT_DIR/$(basename "${BIN_RPMS[0]}")"
}

publish_release() {
  if [[ ! -d "$OUT_DIR" ]] || ! compgen -G "$OUT_DIR/*.rpm" >/dev/null; then
    echo "No prebuilt RPMs in $OUT_DIR; building first..."
    build_rpms
  fi

  if ! command -v gh >/dev/null 2>&1; then
    echo "ERROR: GitHub CLI (gh) is required to publish releases." >&2
    exit 2
  fi
  gh auth status >/dev/null
  # Find COPR problems before anything is published.
  [[ "$PRERELEASE" -eq 1 ]] || packaging/copr-build.sh --check

  if ! git rev-parse "$TAG" >/dev/null 2>&1; then
    echo "==> Creating annotated tag $TAG..."
    git tag -a "$TAG" -m "Release flocate ${VERSION}"
  else
    echo "==> Tag $TAG already exists locally."
  fi

  echo "==> Pushing branch and tag $TAG to origin..."
  git push origin HEAD
  git push origin "$TAG"

  local ASSETS=()
  for f in "$OUT_DIR"/*.rpm "$OUT_DIR"/SHA256SUMS; do
    [[ -f "$f" ]] && ASSETS+=("$f")
  done

  if gh release view "$TAG" >/dev/null 2>&1; then
    echo "==> GitHub Release $TAG already exists; uploading/replacing assets..."
    gh release upload "$TAG" "${ASSETS[@]}" --clobber
  else
    echo "==> Creating GitHub Release $TAG..."
    local GH_ARGS=("$TAG" "${ASSETS[@]}" --title "flocate ${VERSION}")
    if [[ -n "$NOTES_FILE" ]]; then
      GH_ARGS+=(--notes-file "$NOTES_FILE")
    else
      GH_ARGS+=(--generate-notes)
    fi
    if [[ "$PRERELEASE" -eq 1 ]]; then
      GH_ARGS+=(--prerelease)
    fi
    gh release create "${GH_ARGS[@]}"
  fi

  echo "==> Release published:"
  gh release view "$TAG" --json url -q .url

  if [[ "$PRERELEASE" -eq 1 ]]; then
    echo "==> Pre-release: not building in COPR."
    return
  fi
  echo "==> Building $TAG in COPR..."
  if ! packaging/copr-build.sh --tag "$TAG"; then
    echo "ERROR: $TAG is on GitHub but NOT in COPR. Fix the problem and run: packaging/copr-build.sh --tag $TAG" >&2
    exit 1
  fi
}

case "$MODE" in
  rpm-only)
    build_rpms
    ;;
  publish)
    publish_release
    ;;
  full)
    build_rpms
    publish_release
    ;;
esac
