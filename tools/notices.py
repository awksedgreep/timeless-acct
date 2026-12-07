#!/usr/bin/env python3
"""The licenses of what a release binary is built from.

    tools/notices.py [cargo build flags...] > THIRD-PARTY-LICENSES

Every crate compiled into the binary for the default features (or those
given, as cargo takes them) on this host's target: its name, version,
license, and the text of each license or notice file it ships. Crates used
only to build or test are left out, as is timeless-acct itself.

A crate of a git workspace finds its license at the workspace's root. One
that ships none, under a single license, refers to that license's text as
another crate ships it. Any left without one are named on stderr. A text
that is the same as one already given is given once.
"""

import hashlib
import json
import os
import subprocess
import sys

FILES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE")


def metadata(flags):
    host = subprocess.run(
        ["rustc", "-vV"], check=True, capture_output=True, text=True
    ).stdout
    target = next(
        line.split(": ", 1)[1] for line in host.splitlines() if line.startswith("host: ")
    )
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked",
         "--filter-platform", target, *flags],
        check=True, capture_output=True, text=True,
    ).stdout
    return json.loads(out)


def built_into(meta):
    """Package ids reached from the root through normal dependencies."""
    nodes = {node["id"]: node for node in meta["resolve"]["nodes"]}
    root = meta["resolve"]["root"]
    seen = set()
    stack = [root]
    while stack:
        id = stack.pop()
        if id in seen:
            continue
        seen.add(id)
        for dep in nodes[id]["deps"]:
            if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                stack.append(dep["pkg"])
    seen.discard(root)
    return seen


def files_in(dir):
    return [
        os.path.join(dir, name)
        for name in sorted(os.listdir(dir))
        if name.upper().startswith(FILES) and os.path.isfile(os.path.join(dir, name))
    ]


def license_files(package):
    dir = os.path.dirname(package["manifest_path"])
    named = package.get("license_file")
    if named:
        return [os.path.join(dir, named)]
    found = files_in(dir)
    # A crate of a git workspace: up to the checkout it is in.
    if not found and "/git/checkouts/" in dir:
        up = dir
        while not found and "/git/checkouts/" in os.path.dirname(up):
            up = os.path.dirname(up)
            found = files_in(up)
    return found


def main():
    meta = metadata(sys.argv[1:])
    ids = built_into(meta)
    packages = sorted(
        (p for p in meta["packages"] if p["id"] in ids),
        key=lambda p: (p["name"], p["version"]),
    )
    out = sys.stdout
    out.write("Third-party software in timeless-acct\n")
    out.write("=====================================\n\n")
    out.write(
        "timeless-acct is built from these crates, each under its own license.\n"
        "Their license and notice files follow, as each crate ships them.\n\n"
    )
    for p in packages:
        out.write(f"  {p['name']} {p['version']}: {p['license'] or 'see its files'}\n")
    files = {p["id"]: license_files(p) for p in packages}
    # Who ships the text of each single license, for those that do not.
    # A crate under that license alone, or a file named for it, as the
    # LICENSE-APACHE and LICENSE-MIT of a crate under either.
    named_for = {"Apache-2.0": "APACHE", "MIT": "MIT"}
    shipped = {}
    for p in packages:
        name = f"{p['name']} {p['version']}"
        if files[p["id"]] and p["license"] and " " not in p["license"]:
            shipped.setdefault(p["license"], name)
        for license, marker in named_for.items():
            for path in files[p["id"]]:
                if marker in os.path.basename(path).upper():
                    shipped.setdefault(license, f"{name}, {os.path.basename(path)}")
    given = {}
    missing = []
    for p in packages:
        name = f"{p['name']} {p['version']}"
        out.write("\n" + "-" * 72 + "\n")
        out.write(f"{name}\n")
        out.write(f"License: {p['license'] or '-'}\n")
        if p.get("repository"):
            out.write(f"Source: {p['repository']}\n")
        if not files[p["id"]]:
            if p["license"] in shipped:
                out.write(f"\nThe text of {p['license']} is as given for {shipped[p['license']]}.\n")
            else:
                missing.append(name)
        for path in files[p["id"]]:
            with open(path, encoding="utf-8", errors="replace") as f:
                text = f.read().rstrip() + "\n"
            # The same text, but for blank space.
            key = hashlib.sha256(" ".join(text.split()).encode()).hexdigest()
            out.write(f"\n--- {os.path.basename(path)}\n\n")
            if key in given:
                out.write(f"The same as {given[key]}.\n")
            else:
                given[key] = f"{os.path.basename(path)} of {name}"
                out.write(text)
    for name in missing:
        print(f"notices: {name} ships no license file", file=sys.stderr)


if __name__ == "__main__":
    main()
