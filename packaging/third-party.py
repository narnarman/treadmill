#!/usr/bin/env python3
"""Writes the licenses of the crates that are linked into the binary.

    packaging/third-party.py TARGET > THIRD-PARTY.txt

The crates are those cargo links for TARGET, build scripts and macros left
out. Their licenses ask that the text goes along with the binary. A crate
without a license file is an error: somebody has to look at it.
"""

import json
import pathlib
import subprocess
import sys


def main() -> int:
    target = sys.argv[1]
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--format-version=1", "--locked", "--filter-platform", target]
        )
    )
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}

    # What is reached from the command by normal dependencies, and not
    # through a macro, which runs in the compiler.
    def is_macro(package: dict) -> bool:
        return any("proc-macro" in made["kind"] for made in package["targets"])

    waiting = [p["id"] for p in packages.values() if p["name"] == "treadmill-cli"]
    linked = set()
    while waiting:
        current = waiting.pop()
        if current in linked or is_macro(packages[current]):
            continue
        linked.add(current)
        for dependency in nodes[current]["deps"]:
            if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
                waiting.append(dependency["pkg"])

    missing = []
    print("Treadmill contains the following software of others.")
    print("The notices of the Rust standard library are in THIRD-PARTY-rust-library.html.")
    for package in sorted(
        (packages[i] for i in linked if packages[i]["source"]),
        key=lambda package: (package["name"], package["version"]),
    ):
        home = pathlib.Path(package["manifest_path"]).parent
        texts = sorted(
            path
            for path in home.iterdir()
            if path.is_file() and path.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE"))
        )
        if not texts:
            missing.append(package["name"])
        print(f"\n{'=' * 72}\n{package['name']} {package['version']}")
        print(f"License: {package['license']}")
        print(f"Source:  {package['repository'] or 'https://crates.io/crates/' + package['name']}")
        for path in texts:
            print(f"\n--- {path.name}\n")
            print(path.read_text(encoding="utf-8", errors="replace").strip())
    if missing:
        print(f"third-party: no license text in {', '.join(missing)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
