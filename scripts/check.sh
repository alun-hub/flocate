#!/usr/bin/env bash
# Shared quality, security, and consistency checks for flocate.
# Used locally, by release.sh, and by .github/workflows/ci.yml.
#
# Usage:
#   ./scripts/check.sh [--offline] [--ci] [--musl] [--skip-tests]
set -euo pipefail

REPO_ROOT="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
cd "$REPO_ROOT"

OFFLINE=0
CI_MODE=0
CHECK_MUSL=0
SKIP_TESTS=0
MAX_LINES=1000

while [[ $# -gt 0 ]]; do
  case "$1" in
    --offline) OFFLINE=1; shift ;;
    --ci) CI_MODE=1; shift ;;
    --musl) CHECK_MUSL=1; shift ;;
    --skip-tests) SKIP_TESTS=1; shift ;;
    -h|--help)
      sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "ERROR: unknown option: $1" >&2
      exit 2
      ;;
  esac
done

CARGO_FLAGS=(--locked)
PY_LICENSE_FLAGS=(--check-spec)
if [[ "$OFFLINE" -eq 1 ]]; then
  CARGO_FLAGS+=(--offline)
  PY_LICENSE_FLAGS+=(--offline)
fi

step() {
  echo "==> $*"
}

warn_missing() {
  echo "SKIP: $1 (not installed)"
}

# 1. Enforce max source file line count (< 1000 lines per file)
step "Checking source file line limit (< ${MAX_LINES} lines)..."
OVERSIZED=0
while IFS= read -r -d '' file; do
  lines="$(wc -l < "$file")"
  if [[ "$lines" -ge "$MAX_LINES" ]]; then
    echo "ERROR: $file has $lines lines (limit is < ${MAX_LINES})" >&2
    OVERSIZED=1
  fi
done < <(find src tests examples -type f \( -name '*.rs' -o -name '*.html' -o -name '*.css' -o -name '*.js' \) -print0 | sort -z)
if [[ "$OVERSIZED" -ne 0 ]]; then
  exit 1
fi
echo "Line count check OK."

# 2. Compiler warnings denied
step "Running cargo check --all-targets with warnings denied..."
RUSTFLAGS="-D warnings" cargo check --all-targets "${CARGO_FLAGS[@]}"

# 3. Clippy
if cargo clippy --version >/dev/null 2>&1; then
  step "Running cargo clippy --all-targets with warnings denied..."
  cargo clippy --all-targets "${CARGO_FLAGS[@]}" -- -D warnings
elif [[ "$CI_MODE" -eq 1 ]]; then
  echo "ERROR: cargo clippy is required in --ci mode." >&2
  exit 1
else
  warn_missing "cargo clippy"
fi

# 3b. Formatting check (rustfmt)
if cargo fmt --version >/dev/null 2>&1; then
  step "Checking formatting with cargo fmt --all -- --check..."
  cargo fmt --all -- --check
elif [[ "$CI_MODE" -eq 1 ]]; then
  echo "ERROR: cargo fmt is required in --ci mode." >&2
  exit 1
else
  warn_missing "cargo fmt"
fi

# 4. Tests
if [[ "$SKIP_TESTS" -eq 0 ]]; then
  step "Running test suite..."
  cargo test "${CARGO_FLAGS[@]}"
  if [[ "$CHECK_MUSL" -eq 1 ]]; then
    step "Running test suite against static musl target..."
    cargo test "${CARGO_FLAGS[@]}" --target x86_64-unknown-linux-musl
  fi
fi

# 5. Web UI JavaScript validation (external JS files + inline <script> blocks)
if command -v node >/dev/null 2>&1; then
  step "Validating Web UI JavaScript syntax..."
  for js_file in src/web/*.js; do
    if [[ -f "$js_file" ]]; then
      node --check "$js_file"
    fi
  done
  node -e '
    const fs = require("fs");
    const html = fs.readFileSync("src/web/index.html", "utf8");
    const scripts = [...html.matchAll(/<script(?:\s[^>]*)?>([\s\S]*?)<\/script>/g)];
    let checked = 0;
    for (const [, code] of scripts) {
      if (code.trim().length > 0) {
        new Function(code);
        checked++;
      }
    }
    const extCount = fs.readdirSync("src/web").filter((f) => f.endsWith(".js")).length;
    if (checked === 0 && extCount === 0) {
      console.error("ERROR: no Web UI scripts found");
      process.exit(1);
    }
    console.log("Web UI JS syntax OK (" + extCount + " external, " + checked + " inline)");
  '
elif [[ "$CI_MODE" -eq 1 ]]; then
  echo "ERROR: node is required in --ci mode." >&2
  exit 1
else
  warn_missing "node"
fi

# 6. Shell completions drift check
step "Checking shell completions drift..."
cargo build "${CARGO_FLAGS[@]}" --bin flocate
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT
DRIFT=0
for pair in "bash:flocate.bash" "zsh:_flocate" "fish:flocate.fish"; do
  shell_name="${pair%%:*}"
  filename="${pair##*:}"
  target/debug/flocate --completions "$shell_name" > "$TMP_DIR/$filename"
  if ! diff -u "contrib/completions/$filename" "$TMP_DIR/$filename"; then
    echo "ERROR: contrib/completions/$filename is out of date. Run: target/debug/flocate --completions $shell_name > contrib/completions/$filename" >&2
    DRIFT=1
  fi
done
if [[ "$DRIFT" -ne 0 ]]; then
  exit 1
fi
echo "Shell completions OK."

# 7. Third-party licenses & RPM spec License: parity
step "Checking third-party licenses and packaging/flocate.spec..."
python3 packaging/third-party-licenses.py "${PY_LICENSE_FLAGS[@]}" > /dev/null
if [[ "$CHECK_MUSL" -eq 1 ]]; then
  python3 packaging/third-party-licenses.py "${PY_LICENSE_FLAGS[@]}" --target x86_64-unknown-linux-musl > /dev/null
fi
echo "Third-party licenses OK."

# 8. Manpage lint
if command -v groff >/dev/null 2>&1; then
  step "Linting manpage with groff..."
  groff -man -Tutf8 -z -ww doc/flocate.1
  echo "Manpage OK."
elif [[ "$CI_MODE" -eq 1 ]]; then
  echo "ERROR: groff is required in --ci mode." >&2
  exit 1
else
  warn_missing "groff"
fi

# 9. Shell script lint (open-source shellcheck)
if command -v shellcheck >/dev/null 2>&1; then
  step "Linting shell scripts with shellcheck..."
  shellcheck -x scripts/*.sh packaging/*.sh .agents/skills/flocate-release/scripts/*.sh
  echo "shellcheck OK."
else
  warn_missing "shellcheck"
fi

# 10. RPM spec lint (open-source rpmlint)
if command -v rpmlint >/dev/null 2>&1; then
  step "Linting packaging/flocate.spec with rpmlint..."
  rpmlint packaging/flocate.spec
else
  warn_missing "rpmlint"
fi

echo "==> All checks passed."
