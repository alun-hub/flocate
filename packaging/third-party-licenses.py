#!/usr/bin/env python3
"""Write the licenses of all crates and fonts in the flocate binary to stdout.

Run in the repository root. Fails if a crate declares no license or ships no license text, so that
a release never silently lacks a notice it must include.
"""

import json
import pathlib
import subprocess
import sys

# Crates that declare a license but do not include its text in the published package.
KNOWN_WITHOUT_TEXT: set[str] = set()

meta = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--format-version=1", "--locked",
         "--filter-platform=x86_64-unknown-linux-gnu"]
    )
)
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
printed: dict[str, str] = {}
for pkg in sorted((packages[i] for i in seen if i != root), key=lambda p: (p["name"], p["version"])):
    directory = pathlib.Path(pkg["manifest_path"]).parent
    texts = sorted(
        f for f in directory.iterdir()
        if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE"))
    )
    if not pkg["license"] or (not texts and pkg["name"] not in KNOWN_WITHOUT_TEXT):
        missing.append(f"{pkg['name']} {pkg['version']} ({pkg['license']}, {pkg['repository']})")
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
