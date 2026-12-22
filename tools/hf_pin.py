#!/usr/bin/env python3
"""Print pinned catalog artifact entries for files of a public Hugging Face repo.

    python tools/hf_pin.py jesdga/Mistral-5-Nano-Basalt Mistral-5-Nano-Preview-MXFP4.basalt
    python tools/hf_pin.py RadixArk/Qwen4-35B-A3B-Dflash2 config.json model.safetensors --dir qwen4-dflash2

Anonymous requests only (no token): a gated or private repo fails, which is the point - the
runner downloads anonymously too. The revision is resolved to a commit sha (default: main) and
every URL is pinned to it. LFS files take their sha256 and size from the Hub's tree API without
downloading; small non-LFS files are downloaded (into memory) and hashed.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import sys
import urllib.request

API = "https://huggingface.co/api/models"


def get(url: str) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "voltage-gpu-runner-hf-pin"})
    with urllib.request.urlopen(req, timeout=60) as r:
        return r.read()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("repo")
    ap.add_argument("files", nargs="*", help="paths in the repo (default: every file)")
    ap.add_argument("--revision", default="main")
    ap.add_argument("--dir", help="catalog `dir` for the entries (files keep their repo sub-paths below it)")
    ap.add_argument("--max-small", type=int, default=64 << 20, help="largest non-LFS file to download for hashing")
    a = ap.parse_args()

    info = json.loads(get(f"{API}/{a.repo}/revision/{a.revision}"))
    if info.get("gated") or info.get("private"):
        sys.exit(f"{a.repo} is gated or private: the runner cannot download it anonymously")
    sha = info["sha"]
    tree = json.loads(get(f"{API}/{a.repo}/tree/{sha}?recursive=true"))
    files = {e["path"]: e for e in tree if e["type"] == "file"}
    wanted = a.files or sorted(files)
    out = []
    for path in wanted:
        e = files.get(path)
        if e is None:
            sys.exit(f"{path} is not in {a.repo}@{sha}")
        url = f"https://huggingface.co/{a.repo}/resolve/{sha}/{path}"
        if e.get("lfs"):
            digest, size = e["lfs"]["oid"], e["lfs"]["size"]
        else:
            if e["size"] > a.max_small:
                sys.exit(f"{path} is not in LFS and larger than --max-small")
            data = get(url)
            digest, size = hashlib.sha256(data).hexdigest(), len(data)
            if size != e["size"]:
                sys.exit(f"{path}: size {size} != tree size {e['size']}")
        parts = path.split("/")
        entry = {"name": parts[-1], "url": url, "sha256": digest, "size": size}
        sub = "/".join(([a.dir] if a.dir else []) + parts[:-1])
        if sub:
            entry["dir"] = sub
        out.append(entry)
    json.dump({"repo": a.repo, "revision": sha, "artifacts": out}, sys.stdout, indent=2)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
