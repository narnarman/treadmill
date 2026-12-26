#!/usr/bin/env python3
"""Writes the licenses of the crates that are linked into the binary.

    packaging/third-party.py TARGET > THIRD-PARTY.txt

Their licenses ask that the text goes along with the binary. A crate without
a license file is an error: somebody has to look at it.
"""

import pathlib
import sys

from linked import linked


def main() -> int:
    _, packages, _ = linked(sys.argv[1])
    missing = []
    print("Treadmill contains the following software of others.")
    print("The notices of the Rust standard library are in THIRD-PARTY-rust-library.html.")
    for package in sorted(
        (package for package in packages.values() if package["source"]),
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
