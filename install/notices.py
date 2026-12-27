"""The licences of everything that is inside the programs for Linux, the Mac and Windows."""
import glob, json, os, re, subprocess, sys
packs, seen = {}, set()
for T in ["x86_64-unknown-linux-musl", "aarch64-apple-darwin", "x86_64-pc-windows-msvc"]:
    m = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1", "--filter-platform", T, "--locked", "--features", "winfsp"]))
    nodes, root = {n["id"]: n for n in m["resolve"]["nodes"]}, m["resolve"]["root"]
    packs.update({p["id"]: p for p in m["packages"]})
    here, todo = set(), [root]
    while todo:
        i = todo.pop()
        if i in here: continue
        here.add(i)
        todo += [d["pkg"] for d in nodes[i]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
    seen |= here
seen.discard(root)
texts, bare, copyleft = {}, [], []
print("farfold contains the following software. Its licences are below.\n\nRust standard library: MIT OR Apache-2.0\nmusl libc: MIT, Copyright © 2005-2020 Rich Felker, et al.\nWinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos: GPL-3.0 with an exception for open source  https://github.com/winfsp/winfsp")
for p in sorted((packs[i] for i in seen), key=lambda p: p["name"]):
    l, name = p["license"] or "?", f'{p["name"]} {p["version"]}'
    if re.search(r"GPL|\?", l) and not re.search(r"\bOR\b", l):
        # Only on Windows. The source of farfold is open, so everybody can build it with another version of these.
        if l != "LGPL-3.0-only" or p["name"] not in ("winfsp", "winfsp-sys"): sys.exit(f"{name}: look at its licence first: {l}")
        copyleft.append(name)
    print(f"{name}: {l}  {p['repository'] or ''}")
    d = os.path.dirname(p["manifest_path"])
    fs = [f for f in sorted(glob.glob(d + "/*")) if re.match(r"(?i)(licen[sc]e|copying|notice|copyright|unlicense)", os.path.basename(f)) and os.path.isfile(f)]
    if not fs: bare.append(name + ": " + l + ", by " + (", ".join(p["authors"]) or "its authors"))
    for f in fs: texts.setdefault(open(f, errors="replace").read().strip(), []).append(name)
print("\nWithout a licence file of their own (the standard text of the licence applies):\n" + "\n".join(bare))
for f in ["LGPL-3.0-only", "GPL-3.0-only"]: texts[open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "licenses", f + ".txt")).read().strip()] = copyleft
for t, n in texts.items(): print("\n" + "=" * 78 + "\n" + ", ".join(n) + "\n" + "-" * 78 + "\n" + t)
