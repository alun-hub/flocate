#!/usr/bin/env python3
"""Write the licenses of all crates and fonts in the flocate binary to stdout.

Run in the repository root. Fails if a crate declares no license or ships no license text, so that
a release never silently lacks a notice it must include.

Options:
  --target TRIPLE   Cargo target platform (default: x86_64-unknown-linux-gnu)
  --check-spec      Verify every dependency license term is covered in packaging/flocate.spec
"""

import argparse
import json
import pathlib
import re
import subprocess
import sys

# Crates that declare a license but do not include its text in the published package.
KNOWN_WITHOUT_TEXT: set[str] = set()


def normalize_license_terms(expr: str) -> set[str]:
    """Break a crate SPDX/slash expression into normalized leaf license identifiers."""
    cleaned = expr.replace("(", " ").replace(")", " ")
    # Normalize common non-SPDX separators used in older crates.
    cleaned = re.sub(r"\s*/\s*", " OR ", cleaned)
    tokens = re.split(r"\s+(?:OR|AND)\s+", cleaned)
    terms: set[str] = set()
    for tok in tokens:
        t = tok.strip()
        if not t or t.upper() in ("OR", "AND", "WITH"):
            continue
        # Keep exception expressions intact, e.g. "Apache-2.0 WITH LLVM-exception".
        terms.add(re.sub(r"\s+", " ", t))
    return terms


def check_spec_licenses(found_exprs: set[str], spec_path: pathlib.Path) -> list[str]:
    """Return license terms present in dependencies that are absent from flocate.spec License:."""
    spec_text = spec_path.read_text(encoding="utf-8")
    m = re.search(r"^License:\s*(.+)$", spec_text, flags=re.MULTILINE)
    if not m:
        return [f"No License: header found in {spec_path}"]
    spec_terms = normalize_license_terms(m.group(1))
    dep_terms: set[str] = set()
    for expr in found_exprs:
        dep_terms |= normalize_license_terms(expr)
    missing_in_spec = sorted(dep_terms - spec_terms)
    return missing_in_spec


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--target",
        default="x86_64-unknown-linux-gnu",
        help="Target triple passed to cargo metadata --filter-platform",
    )
    parser.add_argument(
        "--check-spec",
        action="store_true",
        help="Check that all dependency licenses are covered by packaging/flocate.spec",
    )
    parser.add_argument(
        "--offline",
        action="store_true",
        help="Pass --offline to cargo metadata",
    )
    args = parser.parse_args()

    cmd = [
        "cargo",
        "metadata",
        "--format-version=1",
        "--locked",
        f"--filter-platform={args.target}",
    ]
    if args.offline:
        cmd.append("--offline")

    meta = json.loads(subprocess.check_output(cmd))
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = meta["resolve"]["root"]

    seen, queue = set(), [root]
    while queue:
        current = queue.pop()
        if current in seen:
            continue
        seen.add(current)
        for dep in nodes[current]["deps"]:
            if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                queue.append(dep["pkg"])

    print("flocate is built from the following third-party crates.")
    missing = []
    found_exprs: set[str] = {"MIT", "OFL-1.1"}
    printed: dict[str, str] = {}
    for pkg in sorted(
        (packages[i] for i in seen if i != root),
        key=lambda p: (p["name"], p["version"]),
    ):
        directory = pathlib.Path(pkg["manifest_path"]).parent
        texts = sorted(
            f
            for f in directory.iterdir()
            if f.is_file()
            and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE"))
        )
        if not pkg["license"] or (not texts and pkg["name"] not in KNOWN_WITHOUT_TEXT):
            missing.append(f"{pkg['name']} {pkg['version']} ({pkg['license']}, {pkg['repository']})")
        if pkg["license"]:
            found_exprs.add(pkg["license"])
        print(f"\n{'=' * 78}\n{pkg['name']} {pkg['version']}\nLicense: {pkg['license']}")
        if pkg["repository"]:
            print(f"Source: {pkg['repository']}")
        for text in texts:
            body = text.read_text(errors="replace").strip()
            origin = f"{pkg['name']} {pkg['version']}, {text.name}"
            if body in printed:
                print(f"\n--- {text.name} ---\n(Same text as {printed[body]})")
            else:
                printed[body] = origin
                print(f"\n--- {text.name} ---\n{body}")

    fonts = pathlib.Path("src/web/fonts/LICENSE").read_text().strip()
    print(f"\n{'=' * 78}\nFonts of the Web UI\nLicense: OFL-1.1\n\n{fonts}")

    if missing:
        sys.exit("No license or license text found for:\n  " + "\n  ".join(missing))

    if args.check_spec:
        missing_in_spec = check_spec_licenses(found_exprs, pathlib.Path("packaging/flocate.spec"))
        if missing_in_spec:
            sys.exit(
                "License terms missing from packaging/flocate.spec License: header:\n  "
                + "\n  ".join(missing_in_spec)
            )


if __name__ == "__main__":
    main()
