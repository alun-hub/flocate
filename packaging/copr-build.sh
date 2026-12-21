#!/usr/bin/env bash
# Build a released flocate version in Fedora COPR.
#
#   packaging/copr-build.sh [--check | --dry-run] [--tag vX.YY] [--release N] [--create-project]
#
# release.sh runs this for every release. Nothing is uploaded if COPR already has the version.
#
#   1. Check the prerequisites, and that the tag on GitHub is the local one.
#   2. Create the sources from the tag and build a source RPM from them.
#   3. Build that source RPM without network access in a Fedora container, like COPR does.
#   4. Upload it to COPR and wait for the result.
#
# --check only checks tools, login and that the repository is public. --dry-run stops after step 3,
# so nothing is uploaded. --release N raises the package release when
# the same version must be built again. --create-project creates the COPR project first.
#
# COPR IS PUBLIC: the source RPM contains the complete source code. The script therefore refuses to
# upload while the GitHub repository is private.
#
# Environment: FLOCATE_COPR_PROJECT (default alun-hub/flocate)
#              FLOCATE_COPR_CHROOTS (default "fedora-44-x86_64 fedora-45-x86_64")
set -euo pipefail

REPO_ROOT="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
PROJECT="${FLOCATE_COPR_PROJECT:-alun-hub/flocate}"
GH_REPO="alun-hub/flocate"
read -ra CHROOTS <<< "${FLOCATE_COPR_CHROOTS:-fedora-44-x86_64 fedora-45-x86_64}"
DRY_RUN=0
CHECK=0
CREATE_PROJECT=0
TAG=""
RELEASE=1

fail() { echo "copr: ERROR: $*" >&2; exit 1; }
info() { echo "copr: $*"; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=1; shift ;;
    --check) CHECK=1; shift ;;
    --create-project) CREATE_PROJECT=1; shift ;;
    --tag) TAG="${2:?--tag needs a value}"; shift 2 ;;
    --release) RELEASE="${2:?--release needs a value}"; shift 2 ;;
    -h|--help) sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

# 1. Prerequisites
[[ -n "$TAG" ]] || TAG="$(git -C "$REPO_ROOT" tag -l 'v[0-9]*' | sort -V | tail -n1)"
[[ "$TAG" =~ ^v[0-9]+\.[0-9]{2}$ ]] || fail "'$TAG' is not a release tag of the form vX.YY"
[[ "$RELEASE" =~ ^[1-9][0-9]*$ ]] || fail "--release must be a positive whole number"
for tool in gh copr-cli rpmbuild podman cargo python3 xz; do
  command -v "$tool" >/dev/null || fail "'$tool' is not installed"
done
if [[ "$DRY_RUN" -eq 0 ]]; then
  [[ "$(gh repo view "$GH_REPO" --json visibility -q .visibility)" == "PUBLIC" ]] \
    || fail "$GH_REPO is private, and COPR would publish its source code. Make it public first."
  copr-cli whoami >/dev/null || fail "copr-cli cannot log in; renew the token at https://copr.fedorainfracloud.org/api/"
fi
if [[ "$CHECK" -eq 1 ]]; then
  info "ready to build in $PROJECT"
  exit 0
fi
COMMIT="$(git -C "$REPO_ROOT" rev-parse "refs/tags/${TAG}^{commit}" 2>/dev/null)" || fail "no local tag $TAG"
REMOTE_COMMIT="$(gh api "repos/${GH_REPO}/commits/${TAG}" -q .sha)" || fail "tag $TAG is not on GitHub"
[[ "$COMMIT" == "$REMOTE_COMMIT" ]] || fail "tag $TAG differs between this clone and GitHub"
if [[ "$DRY_RUN" -eq 0 && "$CREATE_PROJECT" -eq 0 ]]; then
  PACKAGE="$(copr-cli get-package "$PROJECT" --name flocate --with-latest-succeeded-build --with-latest-build --output-format json)" \
    || fail "cannot read package flocate in $PROJECT"
  # Prints the state if the version is built or being built. Anything unexpected must stop the upload.
  STATE="$(python3 -c 'import json, sys
package = json.load(sys.stdin)
for key in ("latest_succeeded_build", "latest_build"):
    build = package[key]
    if build and build["state"] not in ("failed", "canceled"):
        if (build["source_package"] or {}).get("version") == sys.argv[1]:
            print(build["state"], build["id"])
            break' "${TAG#v}-${RELEASE}" <<< "$PACKAGE")" || fail "cannot interpret the answer from COPR"
  case "$STATE" in
    "") ;;
    succeeded*) info "${TAG#v}-${RELEASE} is already in $PROJECT; use --release N to build it again"; exit 0 ;;
    *) fail "${TAG#v}-${RELEASE} is already being built (state and build id: $STATE); wait with: copr-cli watch-build ${STATE#* }" ;;
  esac
fi

# 2. Source RPM
# Not below /tmp: cargo reads configuration from all parent directories, and other users could create
# one there.
BUILD_BASE="${XDG_CACHE_HOME:-$HOME/.cache}/flocate-build"
mkdir -p "$BUILD_BASE"
WORK="$(mktemp -d "$BUILD_BASE/XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
info "creating sources for $TAG ($COMMIT)"
"$REPO_ROOT/packaging/make-sources.sh" "refs/tags/$TAG" "$WORK/SOURCES"
SPEC="$WORK/SOURCES/flocate.spec"
grep -q '^Source1:' "$SPEC" || fail "$TAG predates COPR support (0.61 is the first version that can be built)"
sed -i "s/^Release:.*/Release:        ${RELEASE}%{?dist}/" "$SPEC"
rpmbuild -bs --define "_topdir $WORK" --define "dist %{nil}" "$SPEC" >/dev/null
SRPM="$WORK/SRPMS/flocate-${TAG#v}-${RELEASE}.src.rpm"
[[ -f "$SRPM" ]] || fail "no source RPM was created"

# 3. Offline test builds. COPR chroots have no network access either.
for chroot in "${CHROOTS[@]}"; do
  [[ "$chroot" =~ ^fedora-([0-9]+)-x86_64$ ]] || { info "no local test build for $chroot"; continue; }
  version="${BASH_REMATCH[1]}"
  image="localhost/flocate-copr-test:$version"
  info "test build for $chroot"
  podman build -q --pull=newer -t "$image" - > "$WORK/$chroot-image.log" 2>&1 <<DOCKER \
    || { tail -n 40 "$WORK/$chroot-image.log" >&2; fail "could not prepare the test image for $chroot"; }
FROM registry.fedoraproject.org/fedora:$version
RUN dnf -y -q install rpm-build cargo rustc gcc systemd-rpm-macros && useradd builder
DOCKER
  podman run --rm --network none -v "$SRPM:/flocate.src.rpm:ro,Z" "$image" \
    su builder -c 'rpmbuild --rebuild /flocate.src.rpm' < /dev/null > "$WORK/$chroot.log" 2>&1 \
    || { tail -n 40 "$WORK/$chroot.log" >&2; fail "test build for $chroot failed"; }
done
info "test builds succeeded: $(basename "$SRPM")"
if [[ "$DRY_RUN" -eq 1 ]]; then
  info "dry run: nothing was uploaded to $PROJECT"
  exit 0
fi

# 4. COPR
if [[ "$CREATE_PROJECT" -eq 1 ]]; then
  chroot_args=()
  for chroot in "${CHROOTS[@]}"; do chroot_args+=(--chroot "$chroot"); done
  description=$(cat <<EOF
Fast, standalone fuzzy file locator for Linux written in Rust.

**flocate** combines the instant speed of \`locate\` with typo tolerance, file type filters, content search, disk usage, an interactive terminal UI, and a local Web UI — all backed by a compact, zero-copy \`mmap\` index.

### Highlights

- **Typo-tolerant fuzzy search & smart ranking** — finds \`nginx.conf\` for \`ngnix\`, \`MyConfigFile.rs\` for \`mcf\`, and \`Min Fil.pdf\` for \`minfil\`, while ranking noisy folders (\`.git\`, \`node_modules\`, \`target\`) lower.
- **Powerful filters & sorting** — file types (\`@conf\`, \`@code\`, \`@doc\`, ...), time and size (\`changed:1d\`, \`size:100M\`), wildcards (\`*.conf\`, \`!*.bak\`), and \`--sort changed|size\`.
- **Index-guided content grep** — search inside matching text files (\`-g\` / \`/text\`) with live preview centered on the matched line.
- **Instant disk usage** — see which filesystems, folders, and files use the most space (\`--du\` / \`Alt+D\`) without re-reading the disk.
- **Interactive TUI & local Web UI** — matching features and keybindings in both \`flocate\` and \`flocate --web\` (loopback only, session token auth).
- **KDE Plasma KRunner plugin** — install the optional \`flocate-kde\` package to search from KRunner and the application launcher.
- **Security-first shared index** — uses \`setgid flocate\` (never \`setuid\`-root) with immediate privilege drop and \`R_OK | X_OK\` visibility checks on every directory.

Source code, documentation, and issue tracker: <https://github.com/${GH_REPO}>
EOF
)
  instructions=$(cat <<EOF
Enable this repository and install \`flocate\` (and optionally the KDE Plasma KRunner plugin):

\`\`\`bash
sudo dnf copr enable ${PROJECT}
sudo dnf install flocate

# Optional: search from KRunner in KDE Plasma
sudo dnf install flocate-kde
\`\`\`

Nothing is indexed or started on installation. Enable the timer for the index you want:

\`\`\`bash
# Your home directory, updated about every 30 minutes
systemctl --user enable --now flocate-update.timer

# The whole system, updated daily and included in searches for all users
sudo flocate --update
sudo systemctl enable --now flocate-update.timer
\`\`\`

### Quick start

\`\`\`bash
flocate                     # Interactive terminal UI
flocate --web --open        # Local Web UI on http://127.0.0.1:7878
flocate ngnix @conf         # Typo-tolerant search restricted to config files
flocate @conf -g "listen"   # Search inside matching config files
flocate --du ~/Downloads    # Instant disk usage from the index
man flocate                 # Full manual
\`\`\`
EOF
)
  copr-cli create "${PROJECT#*/}" "${chroot_args[@]}" --enable-net off \
    --description "$description" \
    --instructions "$instructions"
fi
build_args=()
for chroot in "${CHROOTS[@]}"; do build_args+=(--chroot "$chroot"); done
copr-cli build "${build_args[@]}" "$PROJECT" "$SRPM" || fail "the COPR build failed (see the link above)"
info "done: https://copr.fedorainfracloud.org/coprs/${PROJECT}/"
