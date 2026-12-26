#!/usr/bin/env python3
"""Writes what the binary is made of, as a CycloneDX 1.6 document.

    packaging/sbom.py TARGET > treadmill.cdx.json

The time in it is SOURCE_DATE_EPOCH, so the same commit makes the same file.
"""

import datetime
import json
import os
import pathlib
import sys
import tomllib

from linked import linked


def main() -> int:
    target = sys.argv[1]
    command, packages, needs = linked(target)
    lock = tomllib.loads(
        (pathlib.Path(__file__).parent.parent / "Cargo.lock").read_text(encoding="utf-8")
    )
    checksums = {
        (package["name"], package["version"]): package.get("checksum")
        for package in lock["package"]
    }

    def reference(package: dict) -> str:
        return f"pkg:cargo/{package['name']}@{package['version']}"

    def component(package: dict) -> dict:
        described = {
            "type": "library",
            "bom-ref": reference(package),
            "name": package["name"],
            "version": package["version"],
            "scope": "required",
            "licenses": [{"expression": package["license"].replace("/", " OR ")}],
        }
        # Our own crates are not on crates.io, and a purl would say they are.
        if package["source"]:
            described["purl"] = reference(package)
            described["hashes"] = [
                {"alg": "SHA-256", "content": checksums[package["name"], package["version"]]}
            ]
        if package["repository"]:
            described["externalReferences"] = [{"type": "vcs", "url": package["repository"]}]
        return described

    made = datetime.datetime.fromtimestamp(int(os.environ["SOURCE_DATE_EPOCH"]), datetime.UTC)
    program = component(command) | {"type": "application", "name": "treadmill"}
    del program["scope"]
    document = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "version": 1,
        "metadata": {
            "timestamp": made.strftime("%Y-%m-%dT%H:%M:%SZ"),
            "component": program,
            "properties": [{"name": "treadmill:target", "value": target}],
        },
        "components": sorted(
            (component(package) for i, package in packages.items() if i != command["id"]),
            key=lambda described: described["bom-ref"],
        ),
        "dependencies": sorted(
            (
                {
                    "ref": reference(packages[i]),
                    "dependsOn": sorted(reference(packages[needed]) for needed in needed_ids),
                }
                for i, needed_ids in needs.items()
            ),
            key=lambda entry: entry["ref"],
        ),
    }
    json.dump(document, sys.stdout, indent=2)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
