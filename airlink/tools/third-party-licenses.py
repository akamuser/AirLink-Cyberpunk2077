"""Writes THIRD-PARTY-LICENSES.txt for the AirLink release: every Rust library compiled into
AirLink.asi and AirLink.exe, with its licence expression and the licence files it ships (identical
texts are printed once, with the list of libraries that use them).

Usage: python third-party-licenses.py <output file>
Needs cargo on PATH (run from make-release.ps1, which activates the toolchain). Standard library only.
"""

import json
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
WS = os.path.join(REPO, "airlink")
LICENSE_NAME = re.compile(r"^(licen[cs]e|copying|notice|copyright|unlicense)([-._].*)?$", re.I)
# What goes into the release: the DLL (headless) and the stand-alone exe (with its window).
ROOTS = [["-p", "airlink-asi"], ["-p", "airlink-app", "--features", "gui"]]


def cargo(*args):
    r = subprocess.run(["cargo", *args], cwd=WS, capture_output=True, text=True, encoding="utf-8")
    if r.returncode != 0:
        raise SystemExit(f"cargo {' '.join(args)} failed:\n{r.stderr}")
    return r.stdout


def linked_packages():
    """{(name, version)} of the non-workspace crates linked into the release binaries
    (normal dependencies, proc-macros excluded: they run at build time only)."""
    out = set()
    for root in ROOTS:
        for line in cargo("tree", *root, "-e", "normal", "--prefix", "none", "--format", "{p}").splitlines():
            if "(proc-macro)" in line:
                continue
            m = re.match(r"^(\S+) v(\S+)", line.strip())
            if m and not m.group(1).startswith("airlink"):
                out.add((m.group(1), m.group(2)))
    return out


# Licence texts kept next to bundled assets (e.g. fonts\OFL.txt), looked for only when a crate has
# no licence file at its top level.
ASSET_LICENSE = re.compile(r"^(ofl|ufl|.*licen[cs]e.*|.*copying.*)\.(txt|md)$|^[A-Za-z-]+-Regular\.txt$|^egui-icons\.txt$", re.I)


def license_files(pkg_dir):
    found = []
    for n in sorted(os.listdir(pkg_dir)):
        p = os.path.join(pkg_dir, n)
        if os.path.isfile(p) and LICENSE_NAME.match(n):
            with open(p, encoding="utf-8", errors="replace") as f:
                found.append((n, f.read().strip()))
    if not found:
        for sub in sorted(os.listdir(pkg_dir)):
            d = os.path.join(pkg_dir, sub)
            if not os.path.isdir(d) or sub in ("src", "tests", "benches", "examples", "target"):
                continue
            for n in sorted(os.listdir(d)):
                p = os.path.join(d, n)
                if os.path.isfile(p) and ASSET_LICENSE.match(n):
                    with open(p, encoding="utf-8", errors="replace") as f:
                        found.append((f"{sub}/{n}", f.read().strip()))
    return found


def normalise(text):
    return re.sub(r"\s+", " ", text).strip()


def main(out_path):
    meta = json.loads(cargo("metadata", "--format-version", "1"))
    by_key = {(p["name"], p["version"]): p for p in meta["packages"]}
    wanted = sorted(linked_packages())
    rows, texts, missing = [], {}, []
    for key in wanted:
        p = by_key.get(key)
        if not p:
            continue
        lic = p.get("license") or ("see " + p["license_file"] if p.get("license_file") else "unknown")
        repo = p.get("repository") or p.get("homepage") or ""
        rows.append(f"{p['name']} {p['version']}  |  {lic}  |  {repo}")
        files = license_files(os.path.dirname(p["manifest_path"]))
        if not files:
            missing.append(f"{p['name']} {p['version']} ({lic})")
        for fname, text in files:
            k = normalise(text)
            entry = texts.setdefault(k, {"text": text, "users": []})
            entry["users"].append(f"{p['name']} {p['version']} ({fname})")

    with open(os.path.join(REPO, "LICENSE"), encoding="utf-8") as f:
        own = f.read().strip()
    key_note = os.path.join(WS, "crates", "airlink-raop", "keys", "README.md")
    with open(key_note, encoding="utf-8") as f:
        key_text = f.read().strip()

    bar = "=" * 78
    parts = [
        "AirLink - third-party licences",
        bar,
        "",
        "AirLink itself is under the MIT licence (below). It contains, unmodified, the open-source",
        f"libraries listed in section 2 ({len(rows)} Rust crates), each under its own licence. Where a",
        "library offers a choice of licences (\"A OR B\"), AirLink uses it under any of the permissive",
        "options it offers. The full licence texts the libraries ship follow in section 3.",
        "Source code: https://github.com/akamuser/AirLink-Cyberpunk2077",
        "",
        bar,
        "1. AirLink",
        bar,
        "",
        own,
        "",
        "AirPlay key (AirPort Express) - provenance and credit:",
        "",
        key_text,
        "",
        bar,
        f"2. Libraries ({len(rows)}): name version | licence | repository",
        bar,
        "",
        *rows,
        "",
    ]
    if missing:
        parts += [
            "These crates ship no licence file of their own; their licence is the standard text of the",
            "SPDX licence named above (the same texts appear in section 3 for other crates):",
            *("  " + m for m in missing),
            "",
        ]
    parts += [bar, "3. Licence texts", bar, ""]
    for i, e in enumerate(sorted(texts.values(), key=lambda e: (-len(e["users"]), e["users"][0])), 1):
        parts += [f"--- Text {i}, used by: " + ", ".join(e["users"]), "", e["text"], ""]
    with open(out_path, "w", encoding="utf-8", newline="\r\n") as f:
        f.write("\n".join(parts) + "\n")
    print(f"{out_path}: {len(rows)} libraries, {len(texts)} distinct licence texts, {len(missing)} without a licence file")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: third-party-licenses.py <output file>")
    main(sys.argv[1])
