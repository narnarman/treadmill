"""Which crates are linked into the treadmill binary, asked of cargo."""

import json
import subprocess


def linked(target: str) -> tuple[dict, dict[str, dict], dict[str, list[str]]]:
    """The package of the command, the crates of others that are linked into
    it for `target`, and what each of all these needs, by package id.

    Build scripts and macros run in the compiler and are not in the binary,
    so what only they need is left out.
    """
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--format-version=1", "--locked", "--filter-platform", target]
        )
    )
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}

    def is_macro(package: dict) -> bool:
        return any("proc-macro" in made["kind"] for made in package["targets"])

    command = next(p for p in packages.values() if p["name"] == "treadmill-cli")
    needs: dict[str, list[str]] = {}
    waiting = [command["id"]]
    while waiting:
        current = waiting.pop()
        if current in needs:
            continue
        needs[current] = sorted(
            dependency["pkg"]
            for dependency in nodes[current]["deps"]
            if any(kind["kind"] is None for kind in dependency["dep_kinds"])
            and not is_macro(packages[dependency["pkg"]])
        )
        waiting.extend(needs[current])
    return command, {i: packages[i] for i in needs}, needs
