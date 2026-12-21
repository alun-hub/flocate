#!/usr/bin/env bash
set -euo pipefail

# flocate release helper: bumps versions, runs shared checks, builds RPM + SRPM,
# generates SHA256SUMS, tags HEAD, pushes, publishes a GitHub Release, and builds it in Fedora COPR.

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

MODE="full"
MODE_SET=0
NOTES_FILE=""
PRERELEASE=0
BUMP_VERSION=""
CLEAN_DIST=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --rpm-only)
      MODE="rpm-only"
      MODE_SET=1
      shift
      ;;
    --publish)
      MODE="publish"
      MODE_SET=1
      shift
      ;;
    --bump)
      MODE="bump"
      MODE_SET=1
      BUMP_VERSION="${2:-}"
      shift 2
      ;;
    --clean-dist)
      CLEAN_DIST=1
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
Usage: release.sh [--bump VERSION | --rpm-only | --publish] [--clean-dist] [--notes-file FILE] [--prerelease]

Modes:
  (default)        Run checks, build RPM/SRPM, tag, push, publish GitHub Release, and build in COPR.
  --bump VERSION   Update version across all 4 files, refresh Cargo.lock, and add a %changelog template.
  --rpm-only       Run checks and build RPM/SRPM + SHA256SUMS into dist/release-<VERSION>/.
  --publish        Tag, push, and upload artifacts from dist/release-<VERSION>/ to GitHub Releases, then build in COPR.
  --clean-dist     Keep only the 2 most recent release-* directories in dist/ (standalone or with --rpm-only/--publish).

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

clean_dist() {
  if [[ ! -d "$REPO_ROOT/dist" ]]; then
    return 0
  fi
  mapfile -t DIRS < <(find "$REPO_ROOT/dist" -mindepth 1 -maxdepth 1 -type d -name 'release-*' | sort -V)
  local count="${#DIRS[@]}"
  if [[ "$count" -le 2 ]]; then
    return 0
  fi
  local remove_count=$((count - 2))
  for ((i = 0; i < remove_count; i++)); do
    echo "==> Removing old release artifacts: ${DIRS[$i]}"
    rm -rf "${DIRS[$i]}"
  done
}

validate_version_format() {
  local ver="$1"
  if [[ ! "$ver" =~ ^[0-9]+\.[0-9]{2}$ && "$ver" != "0.5" ]]; then
    echo "ERROR: Version '$ver' must have exactly two digits after the dot (e.g. 0.51, 0.60, 0.69)." >&2
    exit 2
  fi
}

bump_version() {
  local new_ver="$1"
  validate_version_format "$new_ver"
  local latest_tag
  latest_tag="$(git tag -l 'v[0-9]*' | sort -V | tail -n1)"
  if [[ -n "$latest_tag" ]]; then
    if [[ "$latest_tag" == "v$new_ver" || "$(printf '%s\n' "$latest_tag" "v$new_ver" | sort -V | tail -n1)" != "v$new_ver" ]]; then
      echo "ERROR: New version $new_ver must be newer than the latest tag $latest_tag." >&2
      exit 2
    fi
  fi

  local today_iso today_rpm
  today_iso="$(date +%Y-%m-%d)"
  today_rpm="$(LC_ALL=C date '+%a %b %d %Y')"

  # Update packaging/flocate.spec Version, reset Release, and prepend a %changelog entry template.
  python3 - "$SPEC_FILE" "$new_ver" "$today_rpm" <<'PY'
import pathlib, re, sys
spec_path = pathlib.Path(sys.argv[1])
ver, rpm_date = sys.argv[2], sys.argv[3]
text = spec_path.read_text(encoding="utf-8")
text, n1 = re.subn(r"^(Version:\s+)\S+$", rf"\g<1>{ver}", text, count=1, flags=re.MULTILINE)
text, n2 = re.subn(r"^(Release:\s+)\S+$", r"\g<1>1%{?dist}", text, count=1, flags=re.MULTILINE)
if n1 != 1 or n2 != 1:
    sys.exit("ERROR: Could not update Version/Release in packaging/flocate.spec")
header = f"* {rpm_date} alun <alun@localhost> - {ver}-1\n- Release {ver}: TODO summarize changes\n\n"
if f"- {ver}-1" not in text:
    text, n3 = re.subn(r"(%changelog\n)", rf"\g<1>{header}", text, count=1)
    if n3 != 1:
        sys.exit("ERROR: Could not locate %changelog in packaging/flocate.spec")
spec_path.write_text(text, encoding="utf-8")
PY

  sed -i "s/^pub const APP_VERSION: &str = \".*\";/pub const APP_VERSION: \&str = \"${new_ver}\";/" src/config.rs
  sed -i "s/^\.TH FLOCATE 1 \"[^\"]*\" \"flocate [^\"]*\"/.TH FLOCATE 1 \"${today_iso}\" \"flocate ${new_ver}\"/" doc/flocate.1
  sed -i "s/^version = \"[^\"]*\"/version = \"${new_ver}.0\"/" Cargo.toml

  echo "==> Refreshing Cargo.lock..."
  cargo check --offline --quiet

  echo "==> Bumped version to ${new_ver}."
  echo "    Edit the new %changelog entry in ${SPEC_FILE}, then commit:"
  echo "    git add Cargo.toml Cargo.lock src/config.rs doc/flocate.1 ${SPEC_FILE}"
  echo "    git commit -m \"Release ${new_ver}\""
}

if [[ "$MODE" == "bump" ]]; then
  if [[ -z "$BUMP_VERSION" ]]; then
    echo "ERROR: --bump requires a VERSION argument (e.g. --bump 0.69)." >&2
    exit 2
  fi
  bump_version "$BUMP_VERSION"
  exit 0
fi

if [[ "$CLEAN_DIST" -eq 1 && "$MODE_SET" -eq 0 ]]; then
  clean_dist
  exit 0
fi

VERSION="$(awk '/^Version:/ {print $2; exit}' "$SPEC_FILE")"
validate_version_format "$VERSION"

# The minor part is compared as an integer by RPM, SemVer and GitHub, so 0.6 is older than 0.51.
# An existing tag for this version is fine: --publish may be rerun.
LATEST_TAG="$(git tag -l 'v[0-9]*' | sort -V | tail -n1)"
if [[ -n "$LATEST_TAG" && "$(printf '%s\n' "$LATEST_TAG" "v$VERSION" | sort -V | tail -n1)" != "v$VERSION" ]]; then
  echo "ERROR: Version $VERSION is older than the latest tag $LATEST_TAG." >&2
  exit 2
fi

TAG="v${VERSION}"
CARGO_VERSION="$(awk -F'"' '/^version[[:space:]]*=/ {print $2; exit}' Cargo.toml)"
LOCK_VERSION="$(awk '/^name = "flocate"$/ {getline; if ($1 == "version") {gsub(/"/, "", $3); print $3; exit}}' Cargo.lock)"
APP_VERSION="$(awk -F'"' '/pub const APP_VERSION/ {print $2; exit}' src/config.rs)"
MAN_VERSION="$(awk -F'"' '/^\.TH FLOCATE / {print $4; exit}' doc/flocate.1)"
CHANGELOG_TOP="$(awk '/^%changelog$/ {getline; print; exit}' "$SPEC_FILE")"

if [[ "$CARGO_VERSION" != "${VERSION}.0" ]]; then
  echo "ERROR: Version mismatch: Cargo.toml has '$CARGO_VERSION', expected '${VERSION}.0'." >&2
  exit 2
fi
if [[ "$LOCK_VERSION" != "${VERSION}.0" ]]; then
  echo "ERROR: Version mismatch: Cargo.lock has '$LOCK_VERSION', expected '${VERSION}.0'." >&2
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
if [[ "$CHANGELOG_TOP" != *"- ${VERSION}-1"* ]]; then
  echo "ERROR: Top %changelog entry in ${SPEC_FILE} does not match '${VERSION}-1': $CHANGELOG_TOP" >&2
  exit 2
fi

OUT_DIR="$REPO_ROOT/dist/release-${VERSION}"

build_rpms() {
  if [[ -n "$(git status --porcelain)" ]]; then
    echo "ERROR: Working tree has uncommitted changes. Commit everything before building an RPM." >&2
    git status -s >&2
    exit 2
  fi

  echo "==> Running shared checks (line limits, check, clippy, tests, JS, completions, licenses, groff, shellcheck, rpmlint)..."
  ./scripts/check.sh --offline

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

  # Copy all binary RPMs (main + subpackages such as flocate-kde; exclude debuginfo/debugsource) and SRPM
  mapfile -t BIN_RPMS < <(find "$TOPDIR/RPMS" -type f -name "*.rpm" ! -name "*debuginfo*" ! -name "*debugsource*" | sort)
  mapfile -t SRC_RPMS < <(find "$TOPDIR/SRPMS" -type f -name "flocate-${VERSION}-*.src.rpm" | sort)

  if [[ ${#BIN_RPMS[@]} -eq 0 ]]; then
    echo "ERROR: No binary RPM found in $TOPDIR/RPMS" >&2
    exit 1
  fi
  local has_main=0 has_kde=0 rpm_file
  for rpm_file in "${BIN_RPMS[@]}"; do
    case "$(basename "$rpm_file")" in
      "flocate-${VERSION}-"*) has_main=1 ;;
      "flocate-kde-${VERSION}-"*) has_kde=1 ;;
    esac
  done
  if [[ "$has_main" -ne 1 ]]; then
    echo "ERROR: Main package flocate-${VERSION}-*.rpm missing in $TOPDIR/RPMS" >&2
    exit 1
  fi
  if [[ "$has_kde" -ne 1 ]]; then
    echo "ERROR: Subpackage flocate-kde-${VERSION}-*.rpm missing in $TOPDIR/RPMS" >&2
    exit 1
  fi

  cp "${BIN_RPMS[@]}" "$OUT_DIR/"
  if [[ ${#SRC_RPMS[@]} -gt 0 ]]; then
    cp "${SRC_RPMS[@]}" "$OUT_DIR/"
  fi

  git rev-parse HEAD > "$OUT_DIR/COMMIT"

  (
    cd "$OUT_DIR"
    sha256sum -- *.rpm > SHA256SUMS
  )

  echo "==> Built release artifacts in $OUT_DIR:"
  ls -lh "$OUT_DIR"
  for rpm_file in "${BIN_RPMS[@]}"; do
    local base
    base="$(basename "$rpm_file")"
    echo "==> Inspecting RPM metadata & file list ($base):"
    rpm -qip "$OUT_DIR/$base"
    rpm -qlp "$OUT_DIR/$base"
  done

  if [[ "$CLEAN_DIST" -eq 1 ]]; then
    clean_dist
  fi
}

publish_release() {
  local HEAD_SHA BUILT_SHA=""
  HEAD_SHA="$(git rev-parse HEAD)"
  if [[ -f "$OUT_DIR/COMMIT" ]]; then
    BUILT_SHA="$(cat "$OUT_DIR/COMMIT")"
  fi
  if [[ ! -d "$OUT_DIR" ]] || ! compgen -G "$OUT_DIR/*.rpm" >/dev/null || [[ "$BUILT_SHA" != "$HEAD_SHA" ]]; then
    if [[ -n "$BUILT_SHA" && "$BUILT_SHA" != "$HEAD_SHA" ]]; then
      echo "==> Artifacts in $OUT_DIR were built from $BUILT_SHA, not HEAD ($HEAD_SHA); rebuilding..."
    else
      echo "No verified RPMs for HEAD in $OUT_DIR; building first..."
    fi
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
    echo "==> GitHub Release $TAG already exists; uploading/replacing assets and updating metadata..."
    gh release upload "$TAG" "${ASSETS[@]}" --clobber
    local EDIT_ARGS=("$TAG" --title "flocate ${VERSION}")
    if [[ -n "$NOTES_FILE" ]]; then
      EDIT_ARGS+=(--notes-file "$NOTES_FILE")
    fi
    if [[ "$PRERELEASE" -eq 1 ]]; then
      EDIT_ARGS+=(--prerelease)
    fi
    gh release edit "${EDIT_ARGS[@]}"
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

  if [[ "$CLEAN_DIST" -eq 1 ]]; then
    clean_dist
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
